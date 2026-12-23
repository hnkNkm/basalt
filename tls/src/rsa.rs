//! RSA signature verification (PKCS#1 v1.5 and RSA-PSS with SHA-256).
//!
//! Fixed-size big integers (up to 4096 bits), Montgomery modular
//! exponentiation; no heap allocation.

use crate::ct_eq;
use crate::sha256::{sha256, Sha256};
use crate::sha512::{sha384, Sha384};

pub const MAX_RSA_BITS: usize = 4096;
const MAX_LIMBS: usize = MAX_RSA_BITS / 64;
const MAX_BYTES: usize = MAX_RSA_BITS / 8;

type Limbs = [u64; MAX_LIMBS];

fn parse_unsigned_be(bytes: &[u8]) -> Result<([u8; MAX_BYTES], usize, usize), ()> {
    let mut start = 0usize;
    while start < bytes.len() && bytes[start] == 0 {
        start += 1;
    }
    let s = &bytes[start..];
    if s.is_empty() || s.len() > MAX_BYTES {
        return Err(());
    }
    let mut out = [0u8; MAX_BYTES];
    // Preserve the normalized value at the *start* of the array and return the
    // length so callers can slice it.
    out[..s.len()].copy_from_slice(s);
    Ok((out, s.len(), 0))
}

fn digits_from_be(bytes: &[u8]) -> Limbs {
    let mut limbs = [0u64; MAX_LIMBS];
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[bytes.len() - 1 - i];
        limbs[i / 8] |= (b as u64) << ((i % 8) * 8);
        i += 1;
    }
    limbs
}

fn cmp_limbs(a: &Limbs, b: &Limbs, n: usize) -> i32 {
    let mut i = n;
    while i > 0 {
        i -= 1;
        if a[i] < b[i] {
            return -1;
        }
        if a[i] > b[i] {
            return 1;
        }
    }
    0
}

#[allow(clippy::needless_range_loop)]
fn sub_mod_limbs(a: &mut Limbs, m: &Limbs, n: usize) {
    let mut borrow = 0u64;
    for i in 0..n {
        let (d1, b1) = a[i].overflowing_sub(m[i]);
        let (d2, b2) = d1.overflowing_sub(borrow);
        a[i] = d2;
        borrow = (b1 as u64) | (b2 as u64);
    }
}

#[allow(clippy::needless_range_loop)]
fn double_mod_limbs(a: &mut Limbs, m: &Limbs, n: usize) {
    let mut carry = 0u64;
    for i in 0..n {
        let next = a[i] >> 63;
        a[i] = (a[i] << 1) | carry;
        carry = next;
    }
    if carry != 0 || cmp_limbs(a, m, n) >= 0 {
        sub_mod_limbs(a, m, n);
    }
}

fn inverse64(a: u64) -> u64 {
    // Newton iteration for a^-1 mod 2^64; a is odd.
    let mut inv = 1u64;
    for _ in 0..6 {
        inv = inv.wrapping_mul(2u64.wrapping_sub(a.wrapping_mul(inv)));
    }
    inv
}

struct MontCtx {
    m: Limbs,
    n: usize,
    n0inv: u64,
    r2: Limbs,
}

impl MontCtx {
    fn new(m: Limbs, n: usize) -> Self {
        let n0inv = inverse64(m[0]).wrapping_neg();
        let mut r2 = [0u64; MAX_LIMBS];
        r2[0] = 1;
        for _ in 0..(128 * n) {
            double_mod_limbs(&mut r2, &m, n);
        }
        Self { m, n, n0inv, r2 }
    }

    #[allow(clippy::needless_range_loop)]
    fn mont_mul(&self, a: &Limbs, b: &Limbs, out: &mut Limbs) {
        let n = self.n;
        let mut t = [0u64; MAX_LIMBS + 2];
        for i in 0..n {
            let ai = a[i] as u128;
            let mut carry = 0u128;
            for j in 0..n {
                let s = t[j] as u128 + ai * b[j] as u128 + carry;
                t[j] = s as u64;
                carry = s >> 64;
            }
            let s = t[n] as u128 + carry;
            t[n] = s as u64;
            t[n + 1] = (s >> 64) as u64;

            let u = t[0].wrapping_mul(self.n0inv);
            let mut carry2 = 0u128;
            for j in 0..n {
                let s = t[j] as u128 + u as u128 * self.m[j] as u128 + carry2;
                if j > 0 {
                    t[j - 1] = s as u64;
                }
                carry2 = s >> 64;
            }
            let s = t[n] as u128 + carry2;
            t[n - 1] = s as u64;
            t[n] = t[n + 1] + (s >> 64) as u64;
            t[n + 1] = 0;
        }
        let mut res = [0u64; MAX_LIMBS];
        res[..n].copy_from_slice(&t[..n]);
        if t[n] != 0 || cmp_limbs(&res, &self.m, n) >= 0 {
            sub_mod_limbs(&mut res, &self.m, n);
        }
        *out = res;
    }

    fn mod_pow(&self, base: &Limbs, exp_bytes: &[u8]) -> Limbs {
        let mut one = [0u64; MAX_LIMBS];
        one[0] = 1;
        let mut one_m = [0u64; MAX_LIMBS];
        self.mont_mul(&one, &self.r2, &mut one_m);
        let mut base_m = [0u64; MAX_LIMBS];
        self.mont_mul(base, &self.r2, &mut base_m);
        let mut result_m = one_m;
        let mut started = false;
        for &byte in exp_bytes {
            for bit in (0..8).rev() {
                if started {
                    let mut sq = [0u64; MAX_LIMBS];
                    self.mont_mul(&result_m, &result_m, &mut sq);
                    result_m = sq;
                }
                if (byte >> bit) & 1 != 0 {
                    let mut prod = [0u64; MAX_LIMBS];
                    self.mont_mul(&result_m, &base_m, &mut prod);
                    result_m = prod;
                    started = true;
                }
            }
        }
        let mut result = [0u64; MAX_LIMBS];
        self.mont_mul(&result_m, &one, &mut result);
        result
    }
}

#[allow(clippy::needless_range_loop)]
fn limbs_to_be(limbs: &Limbs, k: usize, out: &mut [u8]) -> bool {
    if out.len() != k || k > MAX_BYTES {
        return false;
    }
    for i in 0..MAX_LIMBS {
        for j in 0..8 {
            let idx = i * 8 + j;
            let byte = ((limbs[i] >> (j * 8)) & 0xff) as u8;
            if idx < k {
                out[k - 1 - idx] = byte;
            } else if byte != 0 {
                return false;
            }
        }
    }
    true
}

struct PreparedKey {
    ctx: MontCtx,
    k: usize,
    bits: usize,
    exp: [u8; MAX_BYTES],
    exp_len: usize,
}

fn prepare_key(modulus: &[u8], exponent: &[u8]) -> Result<PreparedKey, ()> {
    let (mod_bytes, mod_len, _) = parse_unsigned_be(modulus)?;
    if !(128..=MAX_BYTES).contains(&mod_len) {
        return Err(());
    }
    let bits = (mod_len - 1) * 8 + (8 - mod_bytes[0].leading_zeros() as usize);
    if !(1024..=MAX_RSA_BITS).contains(&bits) {
        return Err(());
    }
    let (exp_bytes, exp_len, _) = parse_unsigned_be(exponent)?;
    if exp_len == 0 {
        return Err(());
    }
    if exp_bytes[exp_len - 1] & 1 == 0 || (exp_len == 1 && exp_bytes[0] <= 1) {
        return Err(());
    }
    let m = digits_from_be(&mod_bytes[..mod_len]);
    if m[0] & 1 == 0 {
        return Err(());
    }
    let mut exp = [0u8; MAX_BYTES];
    exp[..exp_len].copy_from_slice(&exp_bytes[..exp_len]);
    let n = bits.div_ceil(64);
    Ok(PreparedKey {
        ctx: MontCtx::new(m, n),
        k: mod_len,
        bits,
        exp,
        exp_len,
    })
}

/// Raw RSA public operation `sig^e mod n`, returning the k-byte big-endian
/// result. The signature must have exactly k bytes and be < n.
fn rsa_public(key: &PreparedKey, signature: &[u8]) -> Result<[u8; MAX_BYTES], ()> {
    let k = key.k;
    if signature.len() != k {
        return Err(());
    }
    let mut sig_norm = [0u8; MAX_BYTES];
    sig_norm[..k].copy_from_slice(signature);
    let sig_limbs = digits_from_be(&sig_norm[..k]);
    if cmp_limbs(&sig_limbs, &key.ctx.m, key.ctx.n) >= 0 {
        return Err(());
    }
    let m_limbs = key.ctx.mod_pow(&sig_limbs, &key.exp[..key.exp_len]);
    let mut out = [0u8; MAX_BYTES];
    if !limbs_to_be(&m_limbs, k, &mut out[..k]) {
        return Err(());
    }
    Ok(out)
}

#[derive(Clone, Copy)]
enum HashKind {
    Sha256,
    Sha384,
}

impl HashKind {
    fn len(self) -> usize {
        match self {
            HashKind::Sha256 => 32,
            HashKind::Sha384 => 48,
        }
    }
}

enum HashState {
    Sha256(Sha256),
    Sha384(Sha384),
}

impl HashState {
    fn new(kind: HashKind) -> Self {
        match kind {
            HashKind::Sha256 => HashState::Sha256(Sha256::new()),
            HashKind::Sha384 => HashState::Sha384(Sha384::new()),
        }
    }

    fn update(&mut self, data: &[u8]) {
        match self {
            HashState::Sha256(h) => h.update(data),
            HashState::Sha384(h) => h.update(data),
        }
    }

    fn finalize_into(self, out: &mut [u8; 48]) -> usize {
        match self {
            HashState::Sha256(h) => {
                let d = h.finalize();
                out[..32].copy_from_slice(&d);
                32
            }
            HashState::Sha384(h) => {
                let d = h.finalize();
                out.copy_from_slice(&d);
                48
            }
        }
    }
}

fn verify_pkcs1_digest(
    modulus: &[u8],
    exponent: &[u8],
    prefix: &[u8],
    digest: &[u8],
    signature: &[u8],
) -> bool {
    let Ok(key) = prepare_key(modulus, exponent) else {
        return false;
    };
    let Ok(em) = rsa_public(&key, signature) else {
        return false;
    };
    let k = key.k;
    let hlen = digest.len();
    let tlen = prefix.len() + hlen;
    if k < 2 + 8 + 1 + tlen {
        return false;
    }
    let mut expected = [0u8; MAX_BYTES];
    expected[0] = 0x00;
    expected[1] = 0x01;
    let ps_len = k - 3 - tlen;
    for b in &mut expected[2..2 + ps_len] {
        *b = 0xff;
    }
    expected[2 + ps_len] = 0x00;
    let t0 = 3 + ps_len;
    expected[t0..t0 + prefix.len()].copy_from_slice(prefix);
    expected[t0 + prefix.len()..t0 + tlen].copy_from_slice(digest);
    ct_eq(&em[..k], &expected[..k])
}

const PKCS1_SHA256_PREFIX: [u8; 19] = [
    0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05,
    0x00, 0x04, 0x20,
];
const PKCS1_SHA384_PREFIX: [u8; 19] = [
    0x30, 0x41, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02, 0x05,
    0x00, 0x04, 0x30,
];

/// RSASSA-PKCS1-v1_5 verification with SHA-256 DigestInfo.
pub fn verify_pkcs1_sha256_digest(
    modulus: &[u8],
    exponent: &[u8],
    digest: &[u8; 32],
    signature: &[u8],
) -> bool {
    verify_pkcs1_digest(modulus, exponent, &PKCS1_SHA256_PREFIX, digest, signature)
}

/// RSASSA-PKCS1-v1_5 verification over a message (hashes with SHA-256).
pub fn verify_pkcs1_sha256(
    modulus: &[u8],
    exponent: &[u8],
    message: &[u8],
    signature: &[u8],
) -> bool {
    let digest = sha256(message);
    verify_pkcs1_sha256_digest(modulus, exponent, &digest, signature)
}

/// RSASSA-PKCS1-v1_5 verification with SHA-384 DigestInfo.
pub fn verify_pkcs1_sha384_digest(
    modulus: &[u8],
    exponent: &[u8],
    digest: &[u8; 48],
    signature: &[u8],
) -> bool {
    verify_pkcs1_digest(modulus, exponent, &PKCS1_SHA384_PREFIX, digest, signature)
}

/// RSASSA-PKCS1-v1_5 verification over a message (hashes with SHA-384).
pub fn verify_pkcs1_sha384(
    modulus: &[u8],
    exponent: &[u8],
    message: &[u8],
    signature: &[u8],
) -> bool {
    let digest = sha384(message);
    verify_pkcs1_sha384_digest(modulus, exponent, &digest, signature)
}

fn mgf1_xor(kind: HashKind, seed: &[u8], target: &mut [u8]) -> Result<(), ()> {
    let hlen = kind.len();
    let mut counter = 0u32;
    let mut pos = 0usize;
    while pos < target.len() {
        let mut h = HashState::new(kind);
        h.update(seed);
        h.update(&counter.to_be_bytes());
        let mut block = [0u8; 48];
        let n = h.finalize_into(&mut block);
        if n != hlen {
            return Err(());
        }
        let take = (target.len() - pos).min(hlen);
        for i in 0..take {
            target[pos + i] ^= block[i];
        }
        pos += take;
        counter = counter.checked_add(1).ok_or(())?;
    }
    Ok(())
}

fn verify_pss_digest(
    modulus: &[u8],
    exponent: &[u8],
    kind: HashKind,
    digest: &[u8],
    signature: &[u8],
) -> bool {
    let hlen = kind.len();
    if digest.len() != hlen {
        return false;
    }
    let Ok(key) = prepare_key(modulus, exponent) else {
        return false;
    };
    let Ok(em_full) = rsa_public(&key, signature) else {
        return false;
    };
    let em_bits = key.bits.saturating_sub(1);
    let em_len = em_bits.div_ceil(8);
    if !(2 * hlen + 2..=MAX_BYTES).contains(&em_len) {
        return false;
    }
    let skip = key.k - em_len;
    let mut high_bad = 0u8;
    for &b in &em_full[..skip] {
        high_bad |= b;
    }
    if high_bad != 0 {
        return false;
    }
    let em = &em_full[skip..key.k];
    let unused = 8 * em_len - em_bits;
    if unused > 0 && (em[0] >> (8 - unused)) != 0 {
        return false;
    }
    if em[em_len - 1] != 0xbc {
        return false;
    }
    let db_len = em_len - hlen - 1;
    let h_start = db_len;
    let mut h = [0u8; 48];
    h[..hlen].copy_from_slice(&em[h_start..h_start + hlen]);
    let mut db = [0u8; MAX_BYTES];
    db[..db_len].copy_from_slice(&em[..db_len]);
    if mgf1_xor(kind, &h[..hlen], &mut db[..db_len]).is_err() {
        return false;
    }
    // RFC 8017 section 9.1.2 step 7: clear the leftmost unused bits of DB
    // after unmasking.
    if unused > 0 {
        db[0] &= 0xffu8 >> unused;
    }
    let ps_len = db_len - 1 - hlen;
    let mut bad = 0u8;
    for &b in &db[..ps_len] {
        bad |= b;
    }
    if bad != 0 || db[ps_len] != 0x01 {
        return false;
    }
    let salt = &db[ps_len + 1..ps_len + 1 + hlen];
    let mut mprime = HashState::new(kind);
    mprime.update(&[0u8; 8]);
    mprime.update(digest);
    mprime.update(salt);
    let mut h2 = [0u8; 48];
    let n2 = mprime.finalize_into(&mut h2);
    n2 == hlen && ct_eq(&h[..hlen], &h2[..hlen])
}

/// RSASSA-PSS-VERIFY (RFC 8017 section 8.1.2) with SHA-256, MGF1-SHA256 and
/// salt length 32.
pub fn verify_pss_sha256_digest(
    modulus: &[u8],
    exponent: &[u8],
    digest: &[u8; 32],
    signature: &[u8],
) -> bool {
    verify_pss_digest(modulus, exponent, HashKind::Sha256, digest, signature)
}

/// RSA-PSS verification over a message (hashes with SHA-256).
pub fn verify_pss_sha256(
    modulus: &[u8],
    exponent: &[u8],
    message: &[u8],
    signature: &[u8],
) -> bool {
    let digest = sha256(message);
    verify_pss_sha256_digest(modulus, exponent, &digest, signature)
}

/// RSASSA-PSS-VERIFY with SHA-384, MGF1-SHA384 and salt length 48.
pub fn verify_pss_sha384_digest(
    modulus: &[u8],
    exponent: &[u8],
    digest: &[u8; 48],
    signature: &[u8],
) -> bool {
    verify_pss_digest(modulus, exponent, HashKind::Sha384, digest, signature)
}

/// RSA-PSS verification over a message (hashes with SHA-384).
pub fn verify_pss_sha384(
    modulus: &[u8],
    exponent: &[u8],
    message: &[u8],
    signature: &[u8],
) -> bool {
    let digest = sha384(message);
    verify_pss_sha384_digest(modulus, exponent, &digest, signature)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spki_parts(spki: &[u8]) -> (&[u8], &[u8]) {
        // Minimal DER SPKI parse for test fixtures:
        // SEQUENCE { SEQUENCE { OID, NULL }, BIT STRING { SEQUENCE { INTEGER n, INTEGER e } } }
        // Find the BIT STRING payload and parse the two INTEGERs.
        let mut i = 0usize;
        fn tlv<'a>(d: &'a [u8], i: &mut usize) -> (u8, &'a [u8]) {
            let tag = d[*i];
            *i += 1;
            let l0 = d[*i] as usize;
            *i += 1;
            let len = if l0 < 0x80 {
                l0
            } else {
                let n = l0 & 0x7f;
                let mut v = 0usize;
                for _ in 0..n {
                    v = (v << 8) | d[*i] as usize;
                    *i += 1;
                }
                v
            };
            let val = &d[*i..*i + len];
            *i += len;
            (tag, val)
        }
        let (_tag, top) = tlv(spki, &mut i);
        i = 0;
        let (_t, _alg) = tlv(top, &mut i);
        let (tag, bits) = tlv(top, &mut i);
        assert_eq!(tag, 0x03);
        assert_eq!(bits[0], 0);
        let mut j = 0usize;
        let (tag, seq) = tlv(&bits[1..], &mut j);
        assert_eq!(tag, 0x30);
        let mut k = 0usize;
        let (t, n) = tlv(seq, &mut k);
        assert_eq!(t, 0x02);
        let (t2, e) = tlv(seq, &mut k);
        assert_eq!(t2, 0x02);
        (n, e)
    }

    #[test]
    fn rsa1024_pkcs1_and_pss_fixtures() {
        let spki = include_bytes!("testdata/rsa1024_spki.der");
        let (n, e) = spki_parts(spki);
        let msg = include_bytes!("testdata/msg.bin");
        assert!(verify_pkcs1_sha256(
            n,
            e,
            msg,
            include_bytes!("testdata/rsa1024_pkcs1.sig")
        ));
        assert!(verify_pss_sha256(
            n,
            e,
            msg,
            include_bytes!("testdata/rsa1024_pss.sig")
        ));
    }

    #[test]
    fn rsa2048_pkcs1_and_pss_fixtures() {
        let spki = include_bytes!("testdata/rsa2048_spki.der");
        let (n, e) = spki_parts(spki);
        let msg = include_bytes!("testdata/msg.bin");
        let sig1 = include_bytes!("testdata/rsa2048_pkcs1.sig");
        let sig2 = include_bytes!("testdata/rsa2048_pss.sig");
        assert!(verify_pkcs1_sha256(n, e, msg, sig1));
        assert!(verify_pss_sha256(n, e, msg, sig2));
        assert!(!verify_pkcs1_sha256(n, e, msg, sig2));
        assert!(!verify_pss_sha256(n, e, msg, sig1));
        let mut bad = sig1.to_vec();
        bad[10] ^= 1;
        assert!(!verify_pkcs1_sha256(n, e, msg, &bad));
        assert!(!verify_pkcs1_sha256(n, e, b"wrong", sig1));
        // Truncated / leading zero / oversized signatures.
        assert!(!verify_pkcs1_sha256(n, e, msg, &sig1[..255]));
        assert!(!verify_pkcs1_sha256(n, e, msg, &[0u8; 255]));
        let mut over = [0u8; 257];
        over[257 - sig1.len()..].copy_from_slice(sig1);
        assert!(!verify_pkcs1_sha256(n, e, msg, &over));
    }

    #[test]
    fn rsa3072_and_4096_fixtures() {
        for (spki, pkcs1, pss) in [
            (
                include_bytes!("testdata/rsa3072_spki.der").as_slice(),
                include_bytes!("testdata/rsa3072_pkcs1.sig").as_slice(),
                include_bytes!("testdata/rsa3072_pss.sig").as_slice(),
            ),
            (
                include_bytes!("testdata/rsa4096_spki.der").as_slice(),
                include_bytes!("testdata/rsa4096_pkcs1.sig").as_slice(),
                include_bytes!("testdata/rsa4096_pss.sig").as_slice(),
            ),
        ] {
            let (n, e) = spki_parts(spki);
            let msg = include_bytes!("testdata/msg.bin");
            assert!(verify_pkcs1_sha256(n, e, msg, pkcs1));
            assert!(verify_pss_sha256(n, e, msg, pss));
        }
    }

    #[test]
    fn rsa_non_byte_aligned_bits_pss_and_pkcs1() {
        for (spki, pkcs1, pss) in [
            (
                include_bytes!("testdata/rsa2041_spki.der").as_slice(),
                include_bytes!("testdata/rsa2041_pkcs1.sig").as_slice(),
                include_bytes!("testdata/rsa2041_pss.sig").as_slice(),
            ),
            (
                include_bytes!("testdata/rsa2047_spki.der").as_slice(),
                include_bytes!("testdata/rsa2047_pkcs1.sig").as_slice(),
                include_bytes!("testdata/rsa2047_pss.sig").as_slice(),
            ),
        ] {
            let (n, e) = spki_parts(spki);
            let msg = include_bytes!("testdata/msg.bin");
            assert!(verify_pkcs1_sha256(n, e, msg, pkcs1));
            assert!(verify_pss_sha256(n, e, msg, pss));
        }
    }

    #[test]
    fn rejects_malformed_keys() {
        let msg = include_bytes!("testdata/msg.bin");
        let sig = include_bytes!("testdata/rsa2048_pkcs1.sig");
        let spki = include_bytes!("testdata/rsa2048_spki.der");
        let (n, e) = spki_parts(spki);
        assert!(!verify_pkcs1_sha256(&[], e, msg, sig));
        assert!(!verify_pkcs1_sha256(n, &[], msg, sig));
        assert!(!verify_pkcs1_sha256(n, &[0], msg, sig));
        assert!(!verify_pkcs1_sha256(n, &[2], msg, sig));
        assert!(verify_pkcs1_sha256(n, &[0x01, 0x00, 0x01], msg, sig));
        let mut even = n.to_vec();
        even[n.len() - 1] &= 0xfe;
        assert!(!verify_pkcs1_sha256(&even, e, msg, sig));
    }
    #[test]
    fn rsa_sha384_fixtures() {
        let msg = include_bytes!("testdata/msg.bin");
        let (n2048, e2048) = spki_parts(include_bytes!("testdata/rsa2048_spki.der"));
        let p1 = include_bytes!("testdata/rsa2048_pkcs1_sha384.sig");
        let p2 = include_bytes!("testdata/rsa2048_pss_sha384.sig");
        assert!(verify_pkcs1_sha384(n2048, e2048, msg, p1));
        assert!(verify_pss_sha384(n2048, e2048, msg, p2));
        assert!(!verify_pkcs1_sha384(n2048, e2048, msg, p2));
        assert!(!verify_pss_sha384(n2048, e2048, msg, p1));
        assert!(!verify_pkcs1_sha384(n2048, e2048, b"wrong", p1));
        let (n4096, e4096) = spki_parts(include_bytes!("testdata/rsa4096_spki.der"));
        let p1 = include_bytes!("testdata/rsa4096_pkcs1_sha384.sig");
        let p2 = include_bytes!("testdata/rsa4096_pss_sha384.sig");
        assert!(verify_pkcs1_sha384(n4096, e4096, msg, p1));
        assert!(verify_pss_sha384(n4096, e4096, msg, p2));
    }
}
