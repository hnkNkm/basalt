//! ChaCha20, Poly1305 and AEAD_CHACHA20_POLY1305 (RFC 8439).
//!
//! All operations work on caller-provided slices; the AEAD routines encrypt
//! or decrypt in place, which keeps TLS record handling allocation-free.

use crate::ct_eq;

/// One ChaCha20 block.
pub fn block(key: &[u8; 32], counter: u32, nonce: &[u8; 12], out: &mut [u8; 64]) {
    let mut state = [0u32; 16];
    state[0] = 0x61707865;
    state[1] = 0x3320646e;
    state[2] = 0x79622d32;
    state[3] = 0x6b206574;
    for i in 0..8 {
        state[4 + i] =
            u32::from_le_bytes([key[i * 4], key[i * 4 + 1], key[i * 4 + 2], key[i * 4 + 3]]);
    }
    state[12] = counter;
    for i in 0..3 {
        state[13 + i] = u32::from_le_bytes([
            nonce[i * 4],
            nonce[i * 4 + 1],
            nonce[i * 4 + 2],
            nonce[i * 4 + 3],
        ]);
    }
    let mut working = state;
    for _ in 0..10 {
        quarter_round(&mut working, 0, 4, 8, 12);
        quarter_round(&mut working, 1, 5, 9, 13);
        quarter_round(&mut working, 2, 6, 10, 14);
        quarter_round(&mut working, 3, 7, 11, 15);
        quarter_round(&mut working, 0, 5, 10, 15);
        quarter_round(&mut working, 1, 6, 11, 12);
        quarter_round(&mut working, 2, 7, 8, 13);
        quarter_round(&mut working, 3, 4, 9, 14);
    }
    for i in 0..16 {
        let w = working[i].wrapping_add(state[i]);
        out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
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

/// XOR a ChaCha20 keystream (starting at `counter`) into `data` in place.
pub fn xor(key: &[u8; 32], counter: u32, nonce: &[u8; 12], data: &mut [u8]) {
    let mut block_buf = [0u8; 64];
    let mut ctr = counter;
    let mut off = 0usize;
    while off < data.len() {
        block(key, ctr, nonce, &mut block_buf);
        let n = (data.len() - off).min(64);
        for i in 0..n {
            data[off + i] ^= block_buf[i];
        }
        off += n;
        ctr = ctr.wrapping_add(1);
    }
}

/// Streaming Poly1305 authenticator.
pub struct Poly1305 {
    r: [u32; 5],
    h: [u32; 5],
    pad: [u32; 4],
    buf: [u8; 16],
    buf_len: usize,
}

const MASK26: u32 = 0x03ff_ffff;

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

impl Poly1305 {
    pub fn new(key: &[u8; 32]) -> Self {
        let r0 = le32(&key[0..4]) & MASK26;
        let r1 = (le32(&key[3..7]) >> 2) & 0x03ff_ff03;
        let r2 = (le32(&key[6..10]) >> 4) & 0x03ff_c0ff;
        let r3 = (le32(&key[9..13]) >> 6) & 0x03f0_3fff;
        let r4 = (le32(&key[12..16]) >> 8) & 0x000f_ffff;
        let pad = [
            le32(&key[16..20]),
            le32(&key[20..24]),
            le32(&key[24..28]),
            le32(&key[28..32]),
        ];
        Self {
            r: [r0, r1, r2, r3, r4],
            h: [0; 5],
            pad,
            buf: [0; 16],
            buf_len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        if self.buf_len > 0 {
            let take = (16 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 16 {
                let b = self.buf;
                self.process_block(&b, true);
                self.buf_len = 0;
            }
        }
        while data.len() >= 16 {
            let mut b = [0u8; 16];
            b.copy_from_slice(&data[..16]);
            self.process_block(&b, true);
            data = &data[16..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn process_block(&mut self, b: &[u8; 16], full: bool) {
        let mut t = [0u32; 5];
        t[0] = le32(&b[0..4]) & MASK26;
        t[1] = (le32(&b[3..7]) >> 2) & MASK26;
        t[2] = (le32(&b[6..10]) >> 4) & MASK26;
        t[3] = (le32(&b[9..13]) >> 6) & MASK26;
        t[4] = (le32(&b[12..16]) >> 8) & MASK26;
        if full {
            t[4] += 1 << 24;
        }
        let mut h0 = self.h[0] as u64 + t[0] as u64;
        let mut h1 = self.h[1] as u64 + t[1] as u64;
        let mut h2 = self.h[2] as u64 + t[2] as u64;
        let mut h3 = self.h[3] as u64 + t[3] as u64;
        let mut h4 = self.h[4] as u64 + t[4] as u64;

        let r0 = self.r[0] as u64;
        let r1 = self.r[1] as u64;
        let r2 = self.r[2] as u64;
        let r3 = self.r[3] as u64;
        let r4 = self.r[4] as u64;
        let s1 = r1 * 5;
        let s2 = r2 * 5;
        let s3 = r3 * 5;
        let s4 = r4 * 5;

        let d0 = h0 * r0 + h1 * s4 + h2 * s3 + h3 * s2 + h4 * s1;
        let d1 = h0 * r1 + h1 * r0 + h2 * s4 + h3 * s3 + h4 * s2;
        let d2 = h0 * r2 + h1 * r1 + h2 * r0 + h3 * s4 + h4 * s3;
        let d3 = h0 * r3 + h1 * r2 + h2 * r1 + h3 * r0 + h4 * s4;
        let d4 = h0 * r4 + h1 * r3 + h2 * r2 + h3 * r1 + h4 * r0;

        let mut carry = d0 >> 26;
        h0 = d0 & MASK26 as u64;
        let d1 = d1 + carry;
        carry = d1 >> 26;
        h1 = d1 & MASK26 as u64;
        let d2 = d2 + carry;
        carry = d2 >> 26;
        h2 = d2 & MASK26 as u64;
        let d3 = d3 + carry;
        carry = d3 >> 26;
        h3 = d3 & MASK26 as u64;
        let d4 = d4 + carry;
        carry = d4 >> 26;
        h4 = d4 & MASK26 as u64;
        h0 += carry * 5;
        carry = h0 >> 26;
        h0 &= MASK26 as u64;
        h1 += carry;

        self.h = [h0 as u32, h1 as u32, h2 as u32, h3 as u32, h4 as u32];
    }

    pub fn finalize(mut self) -> [u8; 16] {
        if self.buf_len > 0 {
            let n = self.buf_len;
            self.buf[n] = 1;
            for b in &mut self.buf[n + 1..16] {
                *b = 0;
            }
            let b = self.buf;
            self.process_block(&b, false);
        }
        // Fully carry h.
        let mut h0 = self.h[0] as u64;
        let mut h1 = self.h[1] as u64;
        let mut h2 = self.h[2] as u64;
        let mut h3 = self.h[3] as u64;
        let mut h4 = self.h[4] as u64;
        let mut c = h1 >> 26;
        h1 &= MASK26 as u64;
        h2 += c;
        c = h2 >> 26;
        h2 &= MASK26 as u64;
        h3 += c;
        c = h3 >> 26;
        h3 &= MASK26 as u64;
        h4 += c;
        c = h4 >> 26;
        h4 &= MASK26 as u64;
        h0 += c * 5;
        c = h0 >> 26;
        h0 &= MASK26 as u64;
        h1 += c;

        // Compute h - p = h + 5 - 2^130.
        let mut g0 = h0 + 5;
        c = g0 >> 26;
        g0 &= MASK26 as u64;
        let mut g1 = h1 + c;
        c = g1 >> 26;
        g1 &= MASK26 as u64;
        let mut g2 = h2 + c;
        c = g2 >> 26;
        g2 &= MASK26 as u64;
        let mut g3 = h3 + c;
        c = g3 >> 26;
        g3 &= MASK26 as u64;
        let g4 = h4.wrapping_add(c).wrapping_sub(1 << 26);

        // Select h if h < p, g otherwise.
        let mut mask = (g4 >> 63).wrapping_sub(1);
        g0 &= mask;
        g1 &= mask;
        g2 &= mask;
        g3 &= mask;
        let g4_mask = g4 & mask;
        mask = !mask;
        h0 = (h0 & mask) | g0;
        h1 = (h1 & mask) | g1;
        h2 = (h2 & mask) | g2;
        h3 = (h3 & mask) | g3;
        h4 = (h4 & mask) | g4_mask;

        // Pack h to 128 bits and add the pad.
        let h0_32 = ((h0 | (h1 << 26)) & 0xffff_ffff) as u32;
        let h1_32 = (((h1 >> 6) | (h2 << 20)) & 0xffff_ffff) as u32;
        let h2_32 = (((h2 >> 12) | (h3 << 14)) & 0xffff_ffff) as u32;
        let h3_32 = (((h3 >> 18) | (h4 << 8)) & 0xffff_ffff) as u32;

        let mut f = h0_32 as u64 + self.pad[0] as u64;
        let w0 = f as u32;
        f = (f >> 32) + h1_32 as u64 + self.pad[1] as u64;
        let w1 = f as u32;
        f = (f >> 32) + h2_32 as u64 + self.pad[2] as u64;
        let w2 = f as u32;
        f = (f >> 32) + h3_32 as u64 + self.pad[3] as u64;
        let w3 = f as u32;

        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&w0.to_le_bytes());
        out[4..8].copy_from_slice(&w1.to_le_bytes());
        out[8..12].copy_from_slice(&w2.to_le_bytes());
        out[12..16].copy_from_slice(&w3.to_le_bytes());
        out
    }
}

/// Poly1305 one-shot authentication.
pub fn poly1305(key: &[u8; 32], data: &[u8]) -> [u8; 16] {
    let mut p = Poly1305::new(key);
    p.update(data);
    p.finalize()
}

fn poly_key(key: &[u8; 32], nonce: &[u8; 12]) -> [u8; 32] {
    let mut block0 = [0u8; 64];
    block(key, 0, nonce, &mut block0);
    let mut out = [0u8; 32];
    out.copy_from_slice(&block0[..32]);
    out
}

fn poly_input(p: &mut Poly1305, aad: &[u8], ciphertext: &[u8]) {
    p.update(aad);
    let aad_pad = (16 - (aad.len() % 16)) % 16;
    if aad_pad > 0 {
        p.update(&[0u8; 16][..aad_pad]);
    }
    p.update(ciphertext);
    let ct_pad = (16 - (ciphertext.len() % 16)) % 16;
    if ct_pad > 0 {
        p.update(&[0u8; 16][..ct_pad]);
    }
    p.update(&(aad.len() as u64).to_le_bytes());
    p.update(&(ciphertext.len() as u64).to_le_bytes());
}

/// Encrypt `buf` in place and return the 16-byte authentication tag.
pub fn aead_seal_in_place(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    buf: &mut [u8],
) -> [u8; 16] {
    let pk = poly_key(key, nonce);
    xor(key, 1, nonce, buf);
    let mut p = Poly1305::new(&pk);
    poly_input(&mut p, aad, buf);
    p.finalize()
}

/// Verify `tag` and decrypt `buf` in place. Returns false (leaving `buf`
/// untouched) when authentication fails.
pub fn aead_open_in_place(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    buf: &mut [u8],
    tag: &[u8; 16],
) -> bool {
    let pk = poly_key(key, nonce);
    let mut p = Poly1305::new(&pk);
    poly_input(&mut p, aad, buf);
    let expected = p.finalize();
    if !ct_eq(&expected, tag) {
        return false;
    }
    xor(key, 1, nonce, buf);
    true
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
    fn chacha20_block_rfc8439() {
        let key = arr::<32>(&hex(
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
        ));
        let nonce = arr::<12>(&hex("000000090000004a00000000"));
        let mut out = [0u8; 64];
        block(&key, 1, &nonce, &mut out);
        assert_eq!(
            out.as_slice(),
            hex("10f1e7e4d13b5915500fdd1fa32071c4c7d1f4c733c068030422aa9ac3d46c4ed2826446079faa0914c2d705d98b02a2b5129cd1de164eb9cbd083e8a2503c4e")
                .as_slice()
        );
    }

    #[test]
    fn chacha20_encrypt_rfc8439() {
        let key = arr::<32>(&hex(
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
        ));
        let nonce = arr::<12>(&hex("000000000000004a00000000"));
        let mut data = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.".to_vec();
        xor(&key, 1, &nonce, &mut data);
        assert_eq!(
            data.as_slice(),
            hex("6e2e359a2568f98041ba0728dd0d6981e97e7aec1d4360c20a27afccfd9fae0bf91b65c5524733ab8f593dabcd62b3571639d624e65152ab8f530c359f0861d807ca0dbf500d6a6156a38e088a22b65e52bc514d16ccf806818ce91ab77937365af90bbf74a35be6b40b8eedf2785e42874d")
                .as_slice()
        );
    }

    #[test]
    fn poly1305_rfc8439() {
        let key = arr::<32>(&hex(
            "85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b",
        ));
        let tag = poly1305(&key, b"Cryptographic Forum Research Group");
        assert_eq!(
            tag.as_slice(),
            hex("a8061dc1305136c6c22b8baf0c0127a9").as_slice()
        );
    }

    #[test]
    fn poly1305_streaming_matches_oneshot() {
        let key = arr::<32>(&hex(
            "85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b",
        ));
        let msg = b"Cryptographic Forum Research Group";
        for chunk in [1usize, 3, 7, 15, 16, 17] {
            let mut p = Poly1305::new(&key);
            for c in msg.chunks(chunk) {
                p.update(c);
            }
            assert_eq!(p.finalize(), poly1305(&key, msg));
        }
    }

    #[test]
    fn aead_rfc8439_2_8_2() {
        let key = arr::<32>(&hex(
            "808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f",
        ));
        let nonce = arr::<12>(&hex("070000004041424344454647"));
        let aad = hex("50515253c0c1c2c3c4c5c6c7");
        let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let want_ct = hex("d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d63dbea45e8ca9671282fafb69da92728b1a71de0a9e060b2905d6a5b67ecd3b3692ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc3ff4def08e4b7a9de576d26586cec64b6116");
        let want_tag = arr::<16>(&hex("1ae10b594f09e26a7e902ecbd0600691"));
        let mut buf = plaintext.to_vec();
        let tag = aead_seal_in_place(&key, &nonce, &aad, &mut buf);
        assert_eq!(tag, want_tag);
        assert_eq!(buf, want_ct);
        assert!(aead_open_in_place(&key, &nonce, &aad, &mut buf, &tag));
        assert_eq!(buf.as_slice(), plaintext);
        // Tampered tag fails and leaves ciphertext untouched.
        let mut buf2 = want_ct.clone();
        let mut bad_tag = tag;
        bad_tag[0] ^= 1;
        assert!(!aead_open_in_place(&key, &nonce, &aad, &mut buf2, &bad_tag));
        assert_eq!(buf2, want_ct);
    }

    #[test]
    fn aead_roundtrip_empty_and_multi_block() {
        let key = [7u8; 32];
        let nonce = [9u8; 12];
        for len in [0usize, 1, 63, 64, 65, 1000, 16384] {
            let mut buf: Vec<u8> = (0..len).map(|i| (i * 13 + 5) as u8).collect();
            let orig = buf.clone();
            let tag = aead_seal_in_place(&key, &nonce, b"header", &mut buf);
            assert!(aead_open_in_place(&key, &nonce, b"header", &mut buf, &tag));
            assert_eq!(buf, orig);
            assert!(!aead_open_in_place(&key, &nonce, b"other", &mut buf, &tag));
        }
    }
}
