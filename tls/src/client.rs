//! Minimal TLS 1.3 client (RFC 8446).
//!
//! Scope: TLS 1.3 only, `TLS_CHACHA20_POLY1305_SHA256`, X25519 key exchange,
//! SNI for DNS names, ALPN `http/1.1`, no PSK/resumption, no HelloRetryRequest.
//! The crate performs no syscalls: callers implement [`Transport`] and supply
//! an [`Rng`]. Buffers live in `Vec`s owned by `TlsClient` so the connection
//! state itself is small enough to box on the user heap.

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::chacha20::{aead_open_in_place, aead_seal_in_place};
use crate::ct_eq;
use crate::p256;
use crate::p384;
use crate::rng::Rng;
use crate::rsa;
use crate::sha256::{hkdf_expand_label, hkdf_extract, hmac_sha256, sha256, Sha256};
use crate::x25519;
use crate::x509::{self, PublicKey};

/// Byte transport used by [`TlsClient`].
#[allow(clippy::result_unit_err)]
pub trait Transport {
    /// Read some bytes; returns `Ok(0)` only at clean end-of-stream.
    fn read(&mut self, dst: &mut [u8]) -> Result<usize, ()>;
    /// Write all bytes.
    fn write_all(&mut self, src: &[u8]) -> Result<(), ()>;
    /// Close the underlying transport. Must be idempotent.
    fn close(&mut self);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsError {
    Io,
    Eof,
    UnexpectedMessage,
    BadServerHello,
    UnsupportedVersion,
    UnsupportedCipherSuite,
    HelloRetryRequest,
    UnsupportedGroup,
    BadRecord,
    DecryptFailed,
    RecordTooLarge,
    HandshakeTooLarge,
    Certificate(x509::Error),
    CertificateVerify,
    Finished,
    Alert(u8),
    KeyUpdate,
    UnsupportedAlpn,
    Entropy,
    Buffer,
}

impl TlsError {
    /// Short message suitable for `curl: <message>` diagnostics.
    pub fn message(&self) -> &'static str {
        match self {
            TlsError::Io => "TLS connection failed",
            TlsError::Eof => "TLS unexpected end of stream",
            TlsError::UnexpectedMessage => "TLS unexpected handshake message",
            TlsError::BadServerHello => "TLS handshake failed",
            TlsError::UnsupportedVersion => "TLS 1.3 required",
            TlsError::UnsupportedCipherSuite => "TLS cipher suite unsupported",
            TlsError::HelloRetryRequest => "TLS hello retry request unsupported",
            TlsError::UnsupportedGroup => "TLS key exchange group unsupported",
            TlsError::BadRecord => "TLS record error",
            TlsError::DecryptFailed => "TLS record authentication failed",
            TlsError::RecordTooLarge => "TLS record too large",
            TlsError::HandshakeTooLarge => "TLS handshake message too large",
            TlsError::Certificate(e) => match e {
                x509::Error::HostnameMismatch => "TLS certificate hostname mismatch",
                x509::Error::Expired => "TLS certificate expired",
                x509::Error::NotYetValid => "TLS certificate not yet valid",
                x509::Error::Untrusted => "TLS certificate untrusted",
                x509::Error::BadSignature => "TLS certificate signature invalid",
                x509::Error::NotCa => "TLS certificate issuer is not a CA",
                x509::Error::KeyUsage => "TLS certificate key usage invalid",
                x509::Error::TooDeep => "TLS certificate chain too deep",
                _ => "TLS certificate error",
            },
            TlsError::CertificateVerify => "TLS certificate verify failed",
            TlsError::Finished => "TLS handshake verification failed",
            TlsError::Alert(70) => "TLS 1.3 required",
            TlsError::Alert(_) => "TLS alert received",
            TlsError::KeyUpdate => "TLS key update unsupported",
            TlsError::UnsupportedAlpn => "TLS ALPN negotiation failed",
            TlsError::Entropy => "TLS randomness unavailable",
            TlsError::Buffer => "TLS internal buffer error",
        }
    }
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

const TLS_VERSION_1_2: u16 = 0x0303;
const CIPHER_CHACHA20_POLY1305_SHA256: u16 = 0x1303;
const GROUP_X25519: u16 = 0x001d;
const SIG_RSA_PSS_RSAE_SHA256: u16 = 0x0804;
const SIG_RSA_PSS_RSAE_SHA384: u16 = 0x0805;
const SIG_ECDSA_SECP256R1_SHA256: u16 = 0x0403;
const SIG_ECDSA_SECP384R1_SHA384: u16 = 0x0503;

const MAX_PLAINTEXT: usize = 16384;
const MAX_CIPHERTEXT: usize = MAX_PLAINTEXT + 256;
const MAX_HANDSHAKE_MSG: usize = 20 * 1024;
const MAX_HS_BUF: usize = 36 * 1024;
const MAX_CHAIN_CERTS: usize = 6;

const HRR_RANDOM: [u8; 32] = [
    0xcf, 0x21, 0xad, 0x74, 0xe5, 0x9a, 0x61, 0x11, 0xbe, 0x1d, 0x8c, 0x02, 0x1e, 0x65, 0xb8, 0x91,
    0xc2, 0xa2, 0x11, 0x16, 0x7a, 0xbb, 0x8c, 0x5e, 0x07, 0x9e, 0x09, 0xe2, 0xc8, 0xa8, 0x33, 0x9c,
];

const CERT_VERIFY_CONTEXT: &[u8] = b"TLS 1.3, server CertificateVerify";
const _: () = assert!(CERT_VERIFY_CONTEXT.len() == 33);

#[derive(Clone, Copy)]
struct TrafficKeys {
    key: [u8; 32],
    iv: [u8; 12],
}

#[derive(Clone, Copy)]
#[allow(clippy::large_enum_variant)]
enum LeafKey {
    Rsa {
        modulus: [u8; 512],
        mod_len: usize,
        exponent: [u8; 64],
        exp_len: usize,
    },
    P256([u8; 65]),
    P384([u8; 97]),
}

impl LeafKey {
    fn from_spki(spki: PublicKey<'_>) -> Result<LeafKey, TlsError> {
        match spki {
            PublicKey::Rsa { modulus, exponent } => {
                if modulus.is_empty() || modulus.len() > 512 || exponent.len() > 64 {
                    return Err(TlsError::CertificateVerify);
                }
                let mut m = [0u8; 512];
                m[..modulus.len()].copy_from_slice(modulus);
                let mut e = [0u8; 64];
                e[..exponent.len()].copy_from_slice(exponent);
                Ok(LeafKey::Rsa {
                    modulus: m,
                    mod_len: modulus.len(),
                    exponent: e,
                    exp_len: exponent.len(),
                })
            }
            PublicKey::P256 { point } => {
                if point.len() != 65 {
                    return Err(TlsError::CertificateVerify);
                }
                let mut p = [0u8; 65];
                p.copy_from_slice(point);
                Ok(LeafKey::P256(p))
            }
            PublicKey::P384 { point } => {
                if point.len() != 97 {
                    return Err(TlsError::CertificateVerify);
                }
                let mut p = [0u8; 97];
                p.copy_from_slice(point);
                Ok(LeafKey::P384(p))
            }
            PublicKey::Unsupported => Err(TlsError::CertificateVerify),
        }
    }
}

/// Established or in-progress TLS 1.3 client connection.
pub struct TlsClient<T: Transport> {
    transport: T,
    transcript: Sha256,
    read_keys: Option<TrafficKeys>,
    write_keys: Option<TrafficKeys>,
    read_seq: u64,
    write_seq: u64,
    rec_buf: Vec<u8>,
    rec_pos: usize,
    rec_len: usize,
    rec_type: u8,
    hs_buf: Vec<u8>,
    write_buf: Vec<u8>,
    eof: bool,
    closed: bool,
    transport_closed: bool,
    established: bool,
}

fn put_u16(out: &mut [u8], pos: &mut usize, v: u16) -> Result<(), TlsError> {
    let end = pos.checked_add(2).ok_or(TlsError::Buffer)?;
    if end > out.len() {
        return Err(TlsError::Buffer);
    }
    out[*pos..end].copy_from_slice(&v.to_be_bytes());
    *pos = end;
    Ok(())
}

fn put_bytes<'a>(out: &'a mut [u8], pos: &mut usize, src: &[u8]) -> Result<&'a mut [u8], TlsError> {
    let end = pos.checked_add(src.len()).ok_or(TlsError::Buffer)?;
    if end > out.len() {
        return Err(TlsError::Buffer);
    }
    out[*pos..end].copy_from_slice(src);
    let start = *pos;
    *pos = end;
    Ok(&mut out[start..end])
}

fn read_u16(data: &[u8], pos: &mut usize) -> Result<u16, TlsError> {
    let end = pos.checked_add(2).ok_or(TlsError::BadRecord)?;
    if end > data.len() {
        return Err(TlsError::BadRecord);
    }
    let v = u16::from_be_bytes([data[*pos], data[*pos + 1]]);
    *pos = end;
    Ok(v)
}

fn read_u24(data: &[u8], pos: &mut usize) -> Result<u32, TlsError> {
    let end = pos.checked_add(3).ok_or(TlsError::BadRecord)?;
    if end > data.len() {
        return Err(TlsError::BadRecord);
    }
    let v = ((data[*pos] as u32) << 16) | ((data[*pos + 1] as u32) << 8) | data[*pos + 2] as u32;
    *pos = end;
    Ok(v)
}

fn read_slice<'a>(data: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8], TlsError> {
    let end = pos.checked_add(len).ok_or(TlsError::BadRecord)?;
    if end > data.len() {
        return Err(TlsError::BadRecord);
    }
    let s = &data[*pos..end];
    *pos = end;
    Ok(s)
}

fn is_ipv4_literal(host: &[u8]) -> bool {
    let mut parts = 0usize;
    let mut digits = 0usize;
    let mut val = 0u32;
    for &c in host {
        if c == b'.' {
            if digits == 0 || val > 255 {
                return false;
            }
            parts += 1;
            digits = 0;
            val = 0;
        } else if c.is_ascii_digit() {
            if digits >= 3 {
                return false;
            }
            val = val * 10 + (c - b'0') as u32;
            digits += 1;
        } else {
            return false;
        }
    }
    if digits == 0 || val > 255 {
        return false;
    }
    parts += 1;
    parts == 4
}

fn validate_host(host: &[u8]) -> Result<(), TlsError> {
    if host.is_empty() || host.len() > 253 || host.contains(&0) {
        return Err(TlsError::Certificate(x509::Error::HostnameMismatch));
    }
    Ok(())
}

fn build_client_hello(
    random: &[u8; 32],
    session_id: &[u8; 32],
    client_pub: &[u8; 32],
    host: &[u8],
    out: &mut [u8; 512],
) -> Result<usize, TlsError> {
    // Handshake body starts after the 4-byte handshake header.
    let mut body = [0u8; 500];
    let mut p = 0usize;
    put_u16(&mut body, &mut p, TLS_VERSION_1_2)?;
    put_bytes(&mut body, &mut p, random)?;
    body[p] = 32;
    p += 1;
    put_bytes(&mut body, &mut p, session_id)?;
    put_u16(&mut body, &mut p, 2)?;
    put_u16(&mut body, &mut p, CIPHER_CHACHA20_POLY1305_SHA256)?;
    body[p] = 1;
    p += 1;
    body[p] = 0;
    p += 1;
    let ext_len_pos = p;
    put_u16(&mut body, &mut p, 0)?;

    let mut push_ext = |ext_type: u16, data: &[u8]| -> Result<(), TlsError> {
        put_u16(&mut body, &mut p, ext_type)?;
        put_u16(&mut body, &mut p, data.len() as u16)?;
        put_bytes(&mut body, &mut p, data)?;
        Ok(())
    };

    if !is_ipv4_literal(host) {
        let mut sni = [0u8; 262];
        let mut q = 0usize;
        put_u16(&mut sni, &mut q, (3 + host.len()) as u16)?;
        sni[q] = 0; // host_name
        q += 1;
        put_u16(&mut sni, &mut q, host.len() as u16)?;
        put_bytes(&mut sni, &mut q, host)?;
        push_ext(0x0000, &sni[..q])?;
    }
    push_ext(0x000a, &[0x00, 0x02, 0x00, 0x1d])?; // supported_groups: x25519
    push_ext(
        0x000d,
        &[
            0x00,
            0x08,
            (SIG_RSA_PSS_RSAE_SHA256 >> 8) as u8,
            SIG_RSA_PSS_RSAE_SHA256 as u8,
            (SIG_RSA_PSS_RSAE_SHA384 >> 8) as u8,
            SIG_RSA_PSS_RSAE_SHA384 as u8,
            (SIG_ECDSA_SECP256R1_SHA256 >> 8) as u8,
            SIG_ECDSA_SECP256R1_SHA256 as u8,
            (SIG_ECDSA_SECP384R1_SHA384 >> 8) as u8,
            SIG_ECDSA_SECP384R1_SHA384 as u8,
        ],
    )?;
    let mut key_share = [0u8; 42];
    let mut q = 0usize;
    put_u16(&mut key_share, &mut q, 36)?;
    put_u16(&mut key_share, &mut q, GROUP_X25519)?;
    put_u16(&mut key_share, &mut q, 32)?;
    put_bytes(&mut key_share, &mut q, client_pub)?;
    push_ext(0x0033, &key_share[..q])?;
    push_ext(0x002b, &[0x02, 0x03, 0x04])?; // supported_versions: TLS 1.3
    push_ext(
        0x0010,
        &[
            0x00, 0x09, 0x08, b'h', b't', b't', b'p', b'/', b'1', b'.', b'1',
        ],
    )?;

    let ext_len = p - (ext_len_pos + 2);
    body[ext_len_pos..ext_len_pos + 2].copy_from_slice(&(ext_len as u16).to_be_bytes());

    let msg_len = p;
    out[0] = 1; // ClientHello
    out[1] = (msg_len >> 16) as u8;
    out[2] = (msg_len >> 8) as u8;
    out[3] = msg_len as u8;
    out[4..4 + msg_len].copy_from_slice(&body[..msg_len]);
    Ok(4 + msg_len)
}

fn parse_server_hello(body: &[u8], session_id: &[u8; 32]) -> Result<[u8; 32], TlsError> {
    let mut p = 0usize;
    let version = read_u16(body, &mut p).map_err(|_| TlsError::BadServerHello)?;
    if version != TLS_VERSION_1_2 {
        return Err(TlsError::BadServerHello);
    }
    let random = read_slice(body, &mut p, 32).map_err(|_| TlsError::BadServerHello)?;
    if random == HRR_RANDOM {
        return Err(TlsError::HelloRetryRequest);
    }
    let sid_len = *body.get(p).ok_or(TlsError::BadServerHello)? as usize;
    p += 1;
    let sid = read_slice(body, &mut p, sid_len).map_err(|_| TlsError::BadServerHello)?;
    if sid_len != 32 || !ct_eq(sid, session_id) {
        return Err(TlsError::BadServerHello);
    }
    let suite = read_u16(body, &mut p).map_err(|_| TlsError::BadServerHello)?;
    if suite != CIPHER_CHACHA20_POLY1305_SHA256 {
        return Err(TlsError::UnsupportedCipherSuite);
    }
    let comp = *body.get(p).ok_or(TlsError::BadServerHello)?;
    p += 1;
    if comp != 0 {
        return Err(TlsError::BadServerHello);
    }
    let ext_len = read_u16(body, &mut p).map_err(|_| TlsError::BadServerHello)? as usize;
    let ext = read_slice(body, &mut p, ext_len).map_err(|_| TlsError::BadServerHello)?;
    if p != body.len() {
        return Err(TlsError::BadServerHello);
    }
    let mut ep = 0usize;
    let mut seen_version = false;
    let mut seen_share = false;
    let mut server_pub = [0u8; 32];
    while ep < ext.len() {
        let et = read_u16(ext, &mut ep).map_err(|_| TlsError::BadServerHello)?;
        let el = read_u16(ext, &mut ep).map_err(|_| TlsError::BadServerHello)? as usize;
        let ed = read_slice(ext, &mut ep, el).map_err(|_| TlsError::BadServerHello)?;
        match et {
            0x002b => {
                if seen_version || ed.len() != 2 || ed != [0x03, 0x04] {
                    return Err(TlsError::UnsupportedVersion);
                }
                seen_version = true;
            }
            0x0033 => {
                if seen_share {
                    return Err(TlsError::BadServerHello);
                }
                let mut kp = 0usize;
                let group = read_u16(ed, &mut kp).map_err(|_| TlsError::BadServerHello)?;
                if group != GROUP_X25519 {
                    return Err(TlsError::UnsupportedGroup);
                }
                let klen = read_u16(ed, &mut kp).map_err(|_| TlsError::BadServerHello)? as usize;
                if klen != 32 || kp + klen != ed.len() {
                    return Err(TlsError::BadServerHello);
                }
                server_pub.copy_from_slice(&ed[kp..kp + 32]);
                seen_share = true;
            }
            0x0029 => return Err(TlsError::UnexpectedMessage),
            _ => return Err(TlsError::BadServerHello),
        }
    }
    if !seen_version || !seen_share {
        return Err(TlsError::BadServerHello);
    }
    Ok(server_pub)
}

fn parse_alpn(ext_data: &[u8]) -> Result<(), TlsError> {
    let mut p = 0usize;
    let list_len = read_u16(ext_data, &mut p).map_err(|_| TlsError::UnsupportedAlpn)? as usize;
    if list_len == 0 || p + list_len != ext_data.len() {
        return Err(TlsError::UnsupportedAlpn);
    }
    let end = p + list_len;
    while p < end {
        let n = *ext_data.get(p).ok_or(TlsError::UnsupportedAlpn)? as usize;
        p += 1;
        let proto = read_slice(ext_data, &mut p, n).map_err(|_| TlsError::UnsupportedAlpn)?;
        if proto != b"http/1.1" {
            return Err(TlsError::UnsupportedAlpn);
        }
    }
    if p != end {
        return Err(TlsError::UnsupportedAlpn);
    }
    Ok(())
}

fn parse_encrypted_extensions(body: &[u8]) -> Result<(), TlsError> {
    let mut p = 0usize;
    let ext_len = read_u16(body, &mut p).map_err(|_| TlsError::UnexpectedMessage)? as usize;
    let ext = read_slice(body, &mut p, ext_len).map_err(|_| TlsError::UnexpectedMessage)?;
    if p != body.len() {
        return Err(TlsError::UnexpectedMessage);
    }
    let mut ep = 0usize;
    let mut seen_alpn = false;
    while ep < ext.len() {
        let et = read_u16(ext, &mut ep).map_err(|_| TlsError::UnexpectedMessage)?;
        let el = read_u16(ext, &mut ep).map_err(|_| TlsError::UnexpectedMessage)? as usize;
        let ed = read_slice(ext, &mut ep, el).map_err(|_| TlsError::UnexpectedMessage)?;
        if et == 0x0010 {
            if seen_alpn {
                return Err(TlsError::UnsupportedAlpn);
            }
            parse_alpn(ed)?;
            seen_alpn = true;
        }
    }
    Ok(())
}

fn parse_certificate_list(body: &[u8]) -> Result<([&[u8]; MAX_CHAIN_CERTS], usize), TlsError> {
    let mut p = 0usize;
    let context = *body.get(p).ok_or(TlsError::UnexpectedMessage)?;
    p += 1;
    if context != 0 {
        return Err(TlsError::UnexpectedMessage);
    }
    let list_len = read_u24(body, &mut p).map_err(|_| TlsError::UnexpectedMessage)? as usize;
    let list = read_slice(body, &mut p, list_len).map_err(|_| TlsError::UnexpectedMessage)?;
    if p != body.len() {
        return Err(TlsError::UnexpectedMessage);
    }
    let mut certs: [&[u8]; MAX_CHAIN_CERTS] = [&[]; MAX_CHAIN_CERTS];
    let mut n = 0usize;
    let mut cp = 0usize;
    while cp < list.len() {
        let clen = read_u24(list, &mut cp).map_err(|_| TlsError::UnexpectedMessage)? as usize;
        if clen == 0 {
            return Err(TlsError::UnexpectedMessage);
        }
        let cert = read_slice(list, &mut cp, clen).map_err(|_| TlsError::UnexpectedMessage)?;
        let ext_len = read_u16(list, &mut cp).map_err(|_| TlsError::UnexpectedMessage)? as usize;
        let _ = read_slice(list, &mut cp, ext_len).map_err(|_| TlsError::UnexpectedMessage)?;
        if n >= MAX_CHAIN_CERTS {
            return Err(TlsError::Certificate(x509::Error::TooDeep));
        }
        certs[n] = cert;
        n += 1;
    }
    if cp != list.len() || n == 0 {
        return Err(TlsError::UnexpectedMessage);
    }
    Ok((certs, n))
}

fn verify_certificate_verify(
    leaf: &LeafKey,
    scheme: u16,
    signature: &[u8],
    transcript_hash: &[u8; 32],
) -> Result<(), TlsError> {
    let mut content = [0u8; 64 + 33 + 1 + 32];
    for b in &mut content[..64] {
        *b = 0x20;
    }
    content[64..64 + 33].copy_from_slice(CERT_VERIFY_CONTEXT);
    content[64 + 33] = 0;
    content[64 + 33 + 1..].copy_from_slice(transcript_hash);
    let ok = match (scheme, leaf) {
        (
            SIG_RSA_PSS_RSAE_SHA256,
            LeafKey::Rsa {
                modulus,
                mod_len,
                exponent,
                exp_len,
            },
        ) => rsa::verify_pss_sha256(
            &modulus[..*mod_len],
            &exponent[..*exp_len],
            &content,
            signature,
        ),
        (
            SIG_RSA_PSS_RSAE_SHA384,
            LeafKey::Rsa {
                modulus,
                mod_len,
                exponent,
                exp_len,
            },
        ) => rsa::verify_pss_sha384(
            &modulus[..*mod_len],
            &exponent[..*exp_len],
            &content,
            signature,
        ),
        (SIG_ECDSA_SECP256R1_SHA256, LeafKey::P256(point)) => {
            p256::verify_sha256(point, &content, signature)
        }
        (SIG_ECDSA_SECP384R1_SHA384, LeafKey::P384(point)) => {
            p384::verify_sha384(point, &content, signature)
        }
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(TlsError::CertificateVerify)
    }
}

fn derive_secret(
    secret: &[u8; 32],
    label: &[u8],
    transcript_hash: &[u8; 32],
) -> Result<[u8; 32], TlsError> {
    let mut out = [0u8; 32];
    hkdf_expand_label(secret, label, transcript_hash, &mut out).map_err(|_| TlsError::Buffer)?;
    Ok(out)
}

fn derive_traffic_keys(secret: &[u8; 32]) -> Result<TrafficKeys, TlsError> {
    let mut key = [0u8; 32];
    let mut iv = [0u8; 12];
    hkdf_expand_label(secret, b"key", &[], &mut key).map_err(|_| TlsError::Buffer)?;
    hkdf_expand_label(secret, b"iv", &[], &mut iv).map_err(|_| TlsError::Buffer)?;
    Ok(TrafficKeys { key, iv })
}

fn make_nonce(iv: &[u8; 12], seq: u64) -> [u8; 12] {
    let mut nonce = *iv;
    let seq_bytes = seq.to_be_bytes();
    for i in 0..8 {
        nonce[4 + i] ^= seq_bytes[i];
    }
    nonce
}

fn read_exact_transport<T: Transport>(
    transport: &mut T,
    buf: &mut [u8],
    allow_eof_at_start: bool,
) -> Result<bool, TlsError> {
    let mut off = 0usize;
    while off < buf.len() {
        match transport.read(&mut buf[off..]) {
            Ok(0) => {
                if off == 0 && allow_eof_at_start {
                    return Ok(false);
                }
                return Err(TlsError::Eof);
            }
            Ok(n) => {
                if n > buf.len() - off {
                    return Err(TlsError::Io);
                }
                off += n;
            }
            Err(()) => return Err(TlsError::Io),
        }
    }
    Ok(true)
}

impl<T: Transport> TlsClient<T> {
    /// Perform a TLS 1.3 handshake over `transport`.
    pub fn connect<R: Rng>(
        host: &[u8],
        anchors: &[&[u8]],
        now_unix: i64,
        rng: &mut R,
        transport: T,
    ) -> Result<Self, TlsError> {
        let mut c = TlsClient {
            transport,
            transcript: Sha256::new(),
            read_keys: None,
            write_keys: None,
            read_seq: 0,
            write_seq: 0,
            rec_buf: vec![0u8; MAX_CIPHERTEXT],
            rec_pos: 0,
            rec_len: 0,
            rec_type: 0,
            hs_buf: Vec::new(),
            write_buf: Vec::new(),
            eof: false,
            closed: false,
            transport_closed: false,
            established: false,
        };
        c.handshake(host, anchors, now_unix, rng)?;
        Ok(c)
    }

    fn handshake<R: Rng>(
        &mut self,
        host: &[u8],
        anchors: &[&[u8]],
        now_unix: i64,
        rng: &mut R,
    ) -> Result<(), TlsError> {
        validate_host(host)?;
        let mut client_random = [0u8; 32];
        let mut session_id = [0u8; 32];
        let mut priv_key = [0u8; 32];
        rng.fill(&mut client_random);
        rng.fill(&mut session_id);
        rng.fill(&mut priv_key);
        let client_pub = x25519::x25519_base(&priv_key);

        let mut hello_msg = [0u8; 512];
        let hello_len = build_client_hello(
            &client_random,
            &session_id,
            &client_pub,
            host,
            &mut hello_msg,
        )?;
        self.transcript.update(&hello_msg[..hello_len]);
        let mut record = [0u8; 517];
        record[0] = 22; // handshake
        record[1] = 0x03;
        record[2] = 0x01;
        let rlen = hello_len as u16;
        record[3..5].copy_from_slice(&rlen.to_be_bytes());
        record[5..5 + hello_len].copy_from_slice(&hello_msg[..hello_len]);
        self.transport
            .write_all(&record[..5 + hello_len])
            .map_err(|_| TlsError::Io)?;

        // ServerHello (plaintext handshake records).
        let (typ, total) = self.next_hs_message(false)?;
        if typ != 2 {
            return Err(TlsError::UnexpectedMessage);
        }
        let server_pub = {
            let body = &self.hs_buf[4..total];
            parse_server_hello(body, &session_id)?
        };
        if self.hs_buf.len() != total {
            return Err(TlsError::UnexpectedMessage);
        }
        self.transcript.update(&self.hs_buf[..total]);
        self.hs_buf.clear();
        self.rec_len = 0;
        self.rec_pos = 0;

        let mut shared =
            x25519::x25519_shared(&priv_key, &server_pub).map_err(|_| TlsError::BadServerHello)?;
        let early_secret = hkdf_extract(&[0u8; 32], &[0u8; 32]);
        let empty_hash = sha256(&[]);
        let derived_early = derive_secret(&early_secret, b"derived", &empty_hash)?;
        let handshake_secret = hkdf_extract(&derived_early, &shared);
        shared.fill(0);
        let sh_hash = self.transcript.clone().finalize();
        let client_hs_secret = derive_secret(&handshake_secret, b"c hs traffic", &sh_hash)?;
        let server_hs_secret = derive_secret(&handshake_secret, b"s hs traffic", &sh_hash)?;
        let client_hs_keys = derive_traffic_keys(&client_hs_secret)?;
        let server_hs_keys = derive_traffic_keys(&server_hs_secret)?;
        let mut client_finished_key = [0u8; 32];
        let mut server_finished_key = [0u8; 32];
        hkdf_expand_label(
            &client_hs_secret,
            b"finished",
            &[],
            &mut client_finished_key,
        )
        .map_err(|_| TlsError::Buffer)?;
        hkdf_expand_label(
            &server_hs_secret,
            b"finished",
            &[],
            &mut server_finished_key,
        )
        .map_err(|_| TlsError::Buffer)?;
        self.read_keys = Some(server_hs_keys);
        self.write_keys = Some(client_hs_keys);
        self.read_seq = 0;
        self.write_seq = 0;
        self.rec_len = 0;
        self.rec_pos = 0;

        // EncryptedExtensions.
        let (typ, total) = self.next_hs_message(true)?;
        if typ != 8 {
            return Err(TlsError::UnexpectedMessage);
        }
        let ee_ok = {
            let body = &self.hs_buf[4..total];
            parse_encrypted_extensions(body)
        };
        ee_ok?;
        self.record_transcript_and_drain(total)?;

        // Certificate.
        let (typ, total) = self.next_hs_message(true)?;
        if typ != 11 {
            return Err(TlsError::UnexpectedMessage);
        }
        let leaf_key = {
            let body = &self.hs_buf[4..total];
            let (certs, n) = parse_certificate_list(body)?;
            x509::verify_server_chain(&certs[..n], anchors, host, now_unix)
                .map_err(TlsError::Certificate)?;
            let leaf = x509::parse_certificate(certs[0]).map_err(TlsError::Certificate)?;
            LeafKey::from_spki(leaf.spki)?
        };
        self.record_transcript_and_drain(total)?;

        // CertificateVerify.
        let (typ, total) = self.next_hs_message(true)?;
        if typ != 15 {
            return Err(TlsError::UnexpectedMessage);
        }
        let cert_verify_hash = self.transcript.clone().finalize();
        let cv_ok = {
            let body = &self.hs_buf[4..total];
            let mut p = 0usize;
            let scheme = read_u16(body, &mut p).map_err(|_| TlsError::CertificateVerify)?;
            if scheme != SIG_RSA_PSS_RSAE_SHA256
                && scheme != SIG_RSA_PSS_RSAE_SHA384
                && scheme != SIG_ECDSA_SECP256R1_SHA256
                && scheme != SIG_ECDSA_SECP384R1_SHA384
            {
                return Err(TlsError::CertificateVerify);
            }
            let sig_len = read_u16(body, &mut p).map_err(|_| TlsError::CertificateVerify)? as usize;
            let sig = read_slice(body, &mut p, sig_len).map_err(|_| TlsError::CertificateVerify)?;
            if p != body.len() {
                return Err(TlsError::CertificateVerify);
            }
            verify_certificate_verify(&leaf_key, scheme, sig, &cert_verify_hash)
        };
        cv_ok?;
        self.record_transcript_and_drain(total)?;

        // Server Finished.
        let (typ, total) = self.next_hs_message(true)?;
        if typ != 20 {
            return Err(TlsError::UnexpectedMessage);
        }
        let finished_hash = self.transcript.clone().finalize();
        let expected = hmac_sha256(&server_finished_key, &finished_hash);
        {
            let body = &self.hs_buf[4..total];
            if body.len() != 32 || !ct_eq(body, &expected) {
                return Err(TlsError::Finished);
            }
        }
        self.record_transcript_and_drain(total)?;
        let after_server_finished = self.transcript.clone().finalize();

        // Master secret and application traffic secrets.
        let derived_hs = derive_secret(&handshake_secret, b"derived", &empty_hash)?;
        let master_secret = hkdf_extract(&derived_hs, &[0u8; 32]);
        let client_app_secret =
            derive_secret(&master_secret, b"c ap traffic", &after_server_finished)?;
        let server_app_secret =
            derive_secret(&master_secret, b"s ap traffic", &after_server_finished)?;
        let client_app_keys = derive_traffic_keys(&client_app_secret)?;
        let server_app_keys = derive_traffic_keys(&server_app_secret)?;

        // Client Finished under the client handshake key.
        let verify_data = hmac_sha256(&client_finished_key, &after_server_finished);
        let mut fin_msg = [0u8; 36];
        fin_msg[0] = 20;
        fin_msg[1] = 0;
        fin_msg[2] = 0;
        fin_msg[3] = 32;
        fin_msg[4..36].copy_from_slice(&verify_data);
        let mut fin_record = [0u8; 128];
        let fin_seq = self.next_write_seq()?;
        let fin_len = self.seal_record_into_with_seq(
            &fin_msg,
            22,
            self.write_keys.ok_or(TlsError::BadRecord)?,
            fin_seq,
            &mut fin_record,
        )?;
        self.transport
            .write_all(&fin_record[..fin_len])
            .map_err(|_| TlsError::Io)?;
        self.transcript.update(&fin_msg);

        self.read_keys = Some(server_app_keys);
        self.write_keys = Some(client_app_keys);
        self.read_seq = 0;
        self.write_seq = 0;
        self.rec_len = 0;
        self.rec_pos = 0;
        self.established = true;
        // Free the handshake assembly buffer; post-handshake messages are
        // tiny and allocate only if the server sends one.
        self.hs_buf = Vec::new();
        Ok(())
    }

    fn record_transcript_and_drain(&mut self, total: usize) -> Result<(), TlsError> {
        let msg = &self.hs_buf[..total];
        self.transcript.update(msg);
        self.hs_buf.drain(..total);
        Ok(())
    }

    fn next_write_seq(&mut self) -> Result<u64, TlsError> {
        let seq = self.write_seq;
        self.write_seq = seq.checked_add(1).ok_or(TlsError::BadRecord)?;
        Ok(seq)
    }

    fn next_read_seq(&mut self) -> Result<u64, TlsError> {
        let seq = self.read_seq;
        self.read_seq = seq.checked_add(1).ok_or(TlsError::BadRecord)?;
        Ok(seq)
    }

    fn fill_hs(&mut self, encrypted: bool) -> Result<bool, TlsError> {
        let got = if encrypted {
            self.read_encrypted_record()?
        } else {
            self.read_plaintext_record()?
        };
        if !got {
            return Ok(false);
        }
        match self.rec_type {
            22 => {
                let start = self.hs_buf.len();
                let add = self.rec_len;
                if start + add > MAX_HS_BUF {
                    return Err(TlsError::HandshakeTooLarge);
                }
                self.hs_buf
                    .extend_from_slice(&self.rec_buf[self.rec_pos..self.rec_pos + add]);
                self.rec_len = 0;
                self.rec_pos = 0;
                Ok(true)
            }
            21 => {
                self.handle_alert_record()?;
                Ok(false)
            }
            _ => Err(TlsError::UnexpectedMessage),
        }
    }

    fn next_hs_message(&mut self, encrypted: bool) -> Result<(u8, usize), TlsError> {
        loop {
            if self.hs_buf.len() >= 4 {
                let typ = self.hs_buf[0];
                let len = ((self.hs_buf[1] as usize) << 16)
                    | ((self.hs_buf[2] as usize) << 8)
                    | self.hs_buf[3] as usize;
                if len > MAX_HANDSHAKE_MSG {
                    return Err(TlsError::HandshakeTooLarge);
                }
                let total = 4 + len;
                if self.hs_buf.len() >= total {
                    return Ok((typ, total));
                }
            }
            if !self.fill_hs(encrypted)? {
                return Err(TlsError::Eof);
            }
        }
    }

    fn read_plaintext_record(&mut self) -> Result<bool, TlsError> {
        let mut header = [0u8; 5];
        if !read_exact_transport(&mut self.transport, &mut header, true)? {
            return Ok(false);
        }
        let typ = header[0];
        let ver = u16::from_be_bytes([header[1], header[2]]);
        let len = u16::from_be_bytes([header[3], header[4]]) as usize;
        if typ == 20 {
            // Legacy ChangeCipherSpec (middlebox compatibility): ignore.
            if ver != TLS_VERSION_1_2 || len != 1 {
                return Err(TlsError::BadRecord);
            }
            let mut b = [0u8; 1];
            if !read_exact_transport(&mut self.transport, &mut b, false)? || b[0] != 1 {
                return Err(TlsError::BadRecord);
            }
            return self.read_plaintext_record();
        }
        if len > MAX_PLAINTEXT {
            return Err(TlsError::RecordTooLarge);
        }
        if typ == 23 {
            return Err(TlsError::BadRecord);
        }
        if typ == 22 && ver != TLS_VERSION_1_2 && ver != 0x0301 {
            return Err(TlsError::BadRecord);
        }
        if typ == 21 && ver != TLS_VERSION_1_2 && ver != 0x0301 {
            return Err(TlsError::BadRecord);
        }
        if typ != 22 && typ != 21 {
            return Err(TlsError::BadRecord);
        }
        let buf = &mut self.rec_buf[..len];
        if !read_exact_transport(&mut self.transport, buf, false)? {
            return Err(TlsError::Eof);
        }
        self.rec_type = typ;
        self.rec_pos = 0;
        self.rec_len = len;
        Ok(true)
    }

    fn read_encrypted_record(&mut self) -> Result<bool, TlsError> {
        let mut header = [0u8; 5];
        if !read_exact_transport(&mut self.transport, &mut header, true)? {
            return Ok(false);
        }
        if header[0] == 20 {
            // Legacy ChangeCipherSpec (middlebox compatibility): ignore.
            if header[1] != 0x03 || header[2] != 0x03 || header[3] != 0 || header[4] != 1 {
                return Err(TlsError::BadRecord);
            }
            let mut b = [0u8; 1];
            if !read_exact_transport(&mut self.transport, &mut b, false)? || b[0] != 1 {
                return Err(TlsError::BadRecord);
            }
            return self.read_encrypted_record();
        }
        if header[0] == 21 {
            // Plaintext alert (still possible before keys are in use).
            let ver = u16::from_be_bytes([header[1], header[2]]);
            if ver != TLS_VERSION_1_2 && ver != 0x0301 {
                return Err(TlsError::BadRecord);
            }
            let len = u16::from_be_bytes([header[3], header[4]]) as usize;
            if !(2..=64).contains(&len) {
                return Err(TlsError::BadRecord);
            }
            if !read_exact_transport(&mut self.transport, &mut self.rec_buf[..len], false)? {
                return Err(TlsError::Eof);
            }
            self.rec_type = 21;
            self.rec_pos = 0;
            self.rec_len = len;
            return Ok(true);
        }
        if header[0] != 23 || header[1] != 0x03 || header[2] != 0x03 {
            return Err(TlsError::BadRecord);
        }
        let len = u16::from_be_bytes([header[3], header[4]]) as usize;
        if !(17..=MAX_CIPHERTEXT).contains(&len) {
            return Err(TlsError::RecordTooLarge);
        }
        if !read_exact_transport(&mut self.transport, &mut self.rec_buf[..len], false)? {
            return Err(TlsError::Eof);
        }
        let keys = self.read_keys.ok_or(TlsError::BadRecord)?;
        let seq = self.next_read_seq()?;
        let nonce = make_nonce(&keys.iv, seq);
        let ct_len = len - 16;
        let mut tag = [0u8; 16];
        tag.copy_from_slice(&self.rec_buf[ct_len..len]);
        if !aead_open_in_place(
            &keys.key,
            &nonce,
            &header,
            &mut self.rec_buf[..ct_len],
            &tag,
        ) {
            return Err(TlsError::DecryptFailed);
        }
        let mut end = ct_len;
        while end > 0 && self.rec_buf[end - 1] == 0 {
            end -= 1;
        }
        if end == 0 {
            return Err(TlsError::BadRecord);
        }
        let inner = self.rec_buf[end - 1];
        let content_len = end - 1;
        if content_len > MAX_PLAINTEXT {
            return Err(TlsError::RecordTooLarge);
        }
        self.rec_type = inner;
        self.rec_pos = 0;
        self.rec_len = content_len;
        Ok(true)
    }

    fn handle_alert_record(&mut self) -> Result<(), TlsError> {
        if self.rec_len < 2 {
            return Err(TlsError::BadRecord);
        }
        let desc = self.rec_buf[self.rec_pos + 1];
        self.rec_len = 0;
        self.rec_pos = 0;
        if desc == 0 {
            self.eof = true;
            Ok(())
        } else {
            Err(TlsError::Alert(desc))
        }
    }

    /// Read decrypted application data. Returns 0 at clean EOF.
    pub fn read(&mut self, dst: &mut [u8]) -> Result<usize, TlsError> {
        if !self.established {
            return Err(TlsError::UnexpectedMessage);
        }
        loop {
            if self.rec_type == 23 && self.rec_pos < self.rec_len {
                let avail = self.rec_len - self.rec_pos;
                let take = avail.min(dst.len());
                dst[..take].copy_from_slice(&self.rec_buf[self.rec_pos..self.rec_pos + take]);
                self.rec_pos += take;
                if self.rec_pos == self.rec_len {
                    self.rec_len = 0;
                    self.rec_pos = 0;
                    self.rec_type = 0;
                }
                return Ok(take);
            }
            if self.eof {
                return Ok(0);
            }
            if !self.read_encrypted_record()? {
                self.eof = true;
                return Ok(0);
            }
            match self.rec_type {
                23 => {}
                21 => {
                    self.handle_alert_record()?;
                    if self.eof {
                        return Ok(0);
                    }
                }
                22 => {
                    let start = self.hs_buf.len();
                    if start + self.rec_len > MAX_HS_BUF {
                        return Err(TlsError::HandshakeTooLarge);
                    }
                    self.hs_buf.extend_from_slice(
                        &self.rec_buf[self.rec_pos..self.rec_pos + self.rec_len],
                    );
                    self.rec_len = 0;
                    self.rec_pos = 0;
                    self.process_post_handshake()?;
                }
                _ => return Err(TlsError::UnexpectedMessage),
            }
        }
    }

    fn process_post_handshake(&mut self) -> Result<(), TlsError> {
        loop {
            if self.hs_buf.len() < 4 {
                return Ok(());
            }
            let typ = self.hs_buf[0];
            let len = ((self.hs_buf[1] as usize) << 16)
                | ((self.hs_buf[2] as usize) << 8)
                | self.hs_buf[3] as usize;
            if len > MAX_HANDSHAKE_MSG {
                return Err(TlsError::HandshakeTooLarge);
            }
            let total = 4 + len;
            if self.hs_buf.len() < total {
                return Ok(());
            }
            match typ {
                4 => {
                    // NewSessionTicket: accepted and ignored (no resumption).
                    self.hs_buf.drain(..total);
                }
                24 => return Err(TlsError::KeyUpdate),
                _ => return Err(TlsError::UnexpectedMessage),
            }
        }
    }

    /// Encrypt and write application data in bounded 16 KiB records.
    pub fn write_all(&mut self, mut src: &[u8]) -> Result<(), TlsError> {
        if !self.established {
            return Err(TlsError::UnexpectedMessage);
        }
        if self.closed {
            return Err(TlsError::Io);
        }
        if src.is_empty() {
            return Ok(());
        }
        let keys = self.write_keys.ok_or(TlsError::BadRecord)?;
        while !src.is_empty() {
            let chunk_len = src.len().min(MAX_PLAINTEXT);
            let ct_len = chunk_len + 1;
            let rec_len = ct_len + 16;
            self.write_buf.clear();
            self.write_buf.resize(5 + rec_len, 0);
            let header = [23u8, 0x03, 0x03, (rec_len >> 8) as u8, rec_len as u8];
            let seq = self.next_write_seq()?;
            let nonce = make_nonce(&keys.iv, seq);
            self.write_buf[5..5 + chunk_len].copy_from_slice(&src[..chunk_len]);
            self.write_buf[5 + chunk_len] = 23;
            let tag = aead_seal_in_place(
                &keys.key,
                &nonce,
                &header,
                &mut self.write_buf[5..5 + ct_len],
            );
            self.write_buf[5 + ct_len..5 + ct_len + 16].copy_from_slice(&tag);
            self.write_buf[..5].copy_from_slice(&header);
            self.transport
                .write_all(&self.write_buf[..5 + rec_len])
                .map_err(|_| TlsError::Io)?;
            src = &src[chunk_len..];
        }
        Ok(())
    }

    /// Send a close_notify alert (best effort) and close the transport.
    pub fn close(&mut self) {
        if !self.transport_closed {
            if self.established && !self.closed {
                if let Some(keys) = self.write_keys {
                    let alert = [1u8, 0u8];
                    let mut record = [0u8; 64];
                    if let Ok(seq) = self.next_write_seq() {
                        if let Ok(len) =
                            self.seal_record_into_with_seq(&alert, 21, keys, seq, &mut record)
                        {
                            let _ = self.transport.write_all(&record[..len]);
                        }
                    }
                }
                self.closed = true;
            }
            self.transport.close();
            self.transport_closed = true;
        }
    }

    fn seal_record_into_with_seq(
        &self,
        plaintext: &[u8],
        inner_type: u8,
        keys: TrafficKeys,
        seq: u64,
        out: &mut [u8],
    ) -> Result<usize, TlsError> {
        if plaintext.len() > MAX_PLAINTEXT {
            return Err(TlsError::RecordTooLarge);
        }
        let ct_len = plaintext.len() + 1;
        let rec_len = ct_len + 16;
        if rec_len > MAX_CIPHERTEXT || out.len() < 5 + rec_len {
            return Err(TlsError::Buffer);
        }
        let header = [23u8, 0x03, 0x03, (rec_len >> 8) as u8, rec_len as u8];
        let nonce = make_nonce(&keys.iv, seq);
        out[5..5 + plaintext.len()].copy_from_slice(plaintext);
        out[5 + plaintext.len()] = inner_type;
        let tag = aead_seal_in_place(&keys.key, &nonce, &header, &mut out[5..5 + ct_len]);
        out[5 + ct_len..5 + ct_len + 16].copy_from_slice(&tag);
        out[..5].copy_from_slice(&header);
        Ok(5 + rec_len)
    }

    /// Send close_notify without closing the transport (useful for callers
    /// that manage fd shutdown themselves).
    pub fn close_notify(&mut self) -> Result<(), TlsError> {
        if !self.established || self.closed {
            return Ok(());
        }
        let keys = self.write_keys.ok_or(TlsError::BadRecord)?;
        let seq = self.next_write_seq()?;
        let alert = [1u8, 0u8];
        let mut record = [0u8; 64];
        let len = self.seal_record_into_with_seq(&alert, 21, keys, seq, &mut record)?;
        self.transport
            .write_all(&record[..len])
            .map_err(|_| TlsError::Io)?;
        self.closed = true;
        Ok(())
    }
}

impl<T: Transport> Drop for TlsClient<T> {
    fn drop(&mut self) {
        self.close();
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

    struct MockTransport {
        input: Vec<u8>,
        pos: usize,
        output: Vec<u8>,
        closed: bool,
    }

    impl MockTransport {
        fn new(input: Vec<u8>) -> Self {
            Self {
                input,
                pos: 0,
                output: Vec::new(),
                closed: false,
            }
        }
    }

    impl Transport for MockTransport {
        fn read(&mut self, dst: &mut [u8]) -> Result<usize, ()> {
            if self.pos >= self.input.len() {
                return Ok(0);
            }
            let take = (self.input.len() - self.pos).min(dst.len());
            dst[..take].copy_from_slice(&self.input[self.pos..self.pos + take]);
            self.pos += take;
            Ok(take)
        }
        fn write_all(&mut self, src: &[u8]) -> Result<(), ()> {
            self.output.extend_from_slice(src);
            Ok(())
        }
        fn close(&mut self) {
            self.closed = true;
        }
    }

    fn test_client(keys: TrafficKeys, input: Vec<u8>) -> TlsClient<MockTransport> {
        TlsClient {
            transport: MockTransport::new(input),
            transcript: Sha256::new(),
            read_keys: Some(keys),
            write_keys: Some(keys),
            read_seq: 0,
            write_seq: 0,
            rec_buf: vec![0u8; MAX_CIPHERTEXT],
            rec_pos: 0,
            rec_len: 0,
            rec_type: 0,
            hs_buf: Vec::new(),
            write_buf: Vec::new(),
            eof: false,
            closed: false,
            transport_closed: false,
            established: true,
        }
    }

    fn keys() -> TrafficKeys {
        TrafficKeys {
            key: [0x11; 32],
            iv: [0x22; 12],
        }
    }

    fn encrypted_record(
        keys: &TrafficKeys,
        seq: u64,
        inner_type: u8,
        content: &[u8],
        pad: usize,
    ) -> Vec<u8> {
        let ct_len = content.len() + 1 + pad;
        let rec_len = ct_len + 16;
        let header = [23u8, 0x03, 0x03, (rec_len >> 8) as u8, rec_len as u8];
        let nonce = make_nonce(&keys.iv, seq);
        let mut out = vec![0u8; 5 + rec_len];
        out[..5].copy_from_slice(&header);
        out[5..5 + content.len()].copy_from_slice(content);
        out[5 + content.len()] = inner_type;
        let tag = aead_seal_in_place(&keys.key, &nonce, &header, &mut out[5..5 + ct_len]);
        out[5 + ct_len..5 + ct_len + 16].copy_from_slice(&tag);
        out
    }

    fn handshake_msg(typ: u8, body: &[u8]) -> Vec<u8> {
        let mut v = vec![typ, 0, 0, 0];
        v[1] = (body.len() >> 16) as u8;
        v[2] = (body.len() >> 8) as u8;
        v[3] = body.len() as u8;
        v.extend_from_slice(body);
        v
    }

    fn server_hello_body(
        random: &[u8; 32],
        session: &[u8; 32],
        suite: u16,
        group: u16,
        key: &[u8; 32],
    ) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&0x0303u16.to_be_bytes());
        b.extend_from_slice(random);
        b.push(32);
        b.extend_from_slice(session);
        b.extend_from_slice(&suite.to_be_bytes());
        b.push(0);
        let mut ext = Vec::new();
        ext.extend_from_slice(&0x002bu16.to_be_bytes());
        ext.extend_from_slice(&2u16.to_be_bytes());
        ext.extend_from_slice(&0x0304u16.to_be_bytes());
        ext.extend_from_slice(&0x0033u16.to_be_bytes());
        ext.extend_from_slice(&36u16.to_be_bytes());
        ext.extend_from_slice(&group.to_be_bytes());
        ext.extend_from_slice(&32u16.to_be_bytes());
        ext.extend_from_slice(key);
        b.extend_from_slice(&(ext.len() as u16).to_be_bytes());
        b.extend_from_slice(&ext);
        b
    }

    #[test]
    fn key_schedule_rfc8448_early_and_derived() {
        let early = hkdf_extract(&[0u8; 32], &[0u8; 32]);
        assert_eq!(
            early.as_slice(),
            hex("33ad0a1c607ec03b09e6cd9893680ce210adf300aa1f2660e1b22e10f170f92a").as_slice()
        );
        let empty = sha256(&[]);
        let derived = derive_secret(&early, b"derived", &empty).unwrap();
        assert_eq!(
            derived.as_slice(),
            hex("6f2615a108c702c5678f54fc9dbab69716c076189c48250cebeac3576c3611ba").as_slice()
        );
    }

    #[test]
    fn client_hello_has_sni_only_for_dns_names() {
        let random = [0x5a; 32];
        let session = [0x3c; 32];
        let pubkey = [0x77; 32];
        let mut msg = [0u8; 512];
        let len = build_client_hello(&random, &session, &pubkey, b"fake.test", &mut msg).unwrap();
        assert_eq!(msg[0], 1);
        assert_eq!(
            ((msg[1] as usize) << 16) | ((msg[2] as usize) << 8) | msg[3] as usize,
            len - 4
        );
        let body = &msg[4..len];
        assert_eq!(&body[..2], &[0x03, 0x03]);
        assert_eq!(&body[2..34], &random);
        assert_eq!(body[34], 32);
        assert_eq!(&body[35..67], &session);
        assert_eq!(&body[67..69], &[0x00, 0x02]);
        assert_eq!(&body[69..71], &[0x13, 0x03]);
        assert_eq!(&body[71..73], &[0x01, 0x00]);
        assert!(body.windows(9).any(|w| w == b"fake.test"));
        assert!(body.windows(3).any(|w| w == [0x02, 0x03, 0x04]));
        assert!(body.windows(8).any(|w| w == b"http/1.1"));
        assert!(body.windows(2).any(|w| w == [0x08, 0x04]));
        assert!(body.windows(2).any(|w| w == [0x04, 0x03]));

        let mut msg_ip = [0u8; 512];
        let len_ip =
            build_client_hello(&random, &session, &pubkey, b"10.0.2.2", &mut msg_ip).unwrap();
        let body_ip = &msg_ip[4..len_ip];
        assert!(!body_ip.windows(8).any(|w| w == b"10.0.2.2"));
        assert!(len_ip < len);
    }

    #[test]
    fn server_hello_parses_and_rejects_invalid() {
        let session = [0x3c; 32];
        let random = [0x12; 32];
        let key = [0x99; 32];
        let body = server_hello_body(
            &random,
            &session,
            CIPHER_CHACHA20_POLY1305_SHA256,
            GROUP_X25519,
            &key,
        );
        assert_eq!(parse_server_hello(&body, &session).unwrap(), key);

        let mut hrr = body.clone();
        hrr[2..34].copy_from_slice(&HRR_RANDOM);
        assert_eq!(
            parse_server_hello(&hrr, &session),
            Err(TlsError::HelloRetryRequest)
        );

        let mut bad_sid = body.clone();
        bad_sid[35] ^= 1;
        assert_eq!(
            parse_server_hello(&bad_sid, &session),
            Err(TlsError::BadServerHello)
        );

        let bad_suite = server_hello_body(&random, &session, 0x1301, GROUP_X25519, &key);
        assert_eq!(
            parse_server_hello(&bad_suite, &session),
            Err(TlsError::UnsupportedCipherSuite)
        );
        let bad_group = server_hello_body(
            &random,
            &session,
            CIPHER_CHACHA20_POLY1305_SHA256,
            0x0017,
            &key,
        );
        assert_eq!(
            parse_server_hello(&bad_group, &session),
            Err(TlsError::UnsupportedGroup)
        );
        let mut trailing = body;
        trailing.push(0);
        assert_eq!(
            parse_server_hello(&trailing, &session),
            Err(TlsError::BadServerHello)
        );
    }

    #[test]
    fn record_write_and_read_roundtrip_padding_and_errors() {
        let k = keys();
        let mut client = test_client(k, Vec::new());
        client.write_all(b"hello").unwrap();
        let written = client.transport.output.clone();
        assert_eq!(written[0], 23);
        assert_eq!(&written[1..3], &[0x03, 0x03]);
        let len = u16::from_be_bytes([written[3], written[4]]) as usize;
        assert_eq!(len, 5 + 1 + 16);

        let mut reader = test_client(k, written.clone());
        let mut buf = [0u8; 16];
        assert_eq!(reader.read(&mut buf).unwrap(), 5);
        assert_eq!(&buf[..5], b"hello");
        assert_eq!(reader.read(&mut buf).unwrap(), 0);

        // Extra inner padding is stripped and doesn't reach the caller.
        let rec = encrypted_record(&k, 0, 23, b"xy", 7);
        let mut reader = test_client(k, rec);
        let mut buf = [0u8; 4];
        assert_eq!(reader.read(&mut buf).unwrap(), 2);
        assert_eq!(&buf[..2], b"xy");

        // Tampered ciphertext/tag is rejected.
        let mut bad = encrypted_record(&k, 0, 23, b"abc", 0);
        let n = bad.len();
        bad[n - 1] ^= 1;
        let mut reader = test_client(k, bad);
        assert_eq!(reader.read(&mut buf), Err(TlsError::DecryptFailed));

        // Sequence-number overflow is rejected before decrypt/seal.
        let rec = encrypted_record(&k, 0, 23, b"a", 0);
        let mut reader = test_client(k, rec);
        reader.read_seq = u64::MAX;
        assert_eq!(reader.read(&mut buf), Err(TlsError::BadRecord));
        let mut writer = test_client(k, Vec::new());
        writer.write_seq = u64::MAX;
        assert_eq!(writer.write_all(b"a"), Err(TlsError::BadRecord));
    }

    #[test]
    fn post_handshake_nst_ignored_and_keyupdate_rejected() {
        let k = keys();
        let nst = handshake_msg(4, &[0, 0, 0, 0]);
        let mut input = encrypted_record(&k, 0, 22, &nst, 0);
        input.extend_from_slice(&encrypted_record(&k, 1, 23, b"response", 0));
        let mut client = test_client(k, input);
        let mut buf = [0u8; 16];
        assert_eq!(client.read(&mut buf).unwrap(), 8);
        assert_eq!(&buf[..8], b"response");

        let ku = handshake_msg(24, &[0]);
        let mut client = test_client(k, encrypted_record(&k, 0, 22, &ku, 0));
        assert_eq!(client.read(&mut buf), Err(TlsError::KeyUpdate));
    }

    #[test]
    fn alert_close_notify_and_fatal() {
        let k = keys();
        let mut client = test_client(k, encrypted_record(&k, 0, 21, &[1, 0], 0));
        let mut buf = [0u8; 4];
        assert_eq!(client.read(&mut buf), Ok(0));
        let mut client = test_client(k, encrypted_record(&k, 0, 21, &[2, 40], 0));
        assert_eq!(client.read(&mut buf), Err(TlsError::Alert(40)));
        let mut client = test_client(k, encrypted_record(&k, 0, 21, &[2, 70], 0));
        assert_eq!(client.read(&mut buf), Err(TlsError::Alert(70)));
        assert_eq!(TlsError::Alert(70).message(), "TLS 1.3 required");
    }

    #[test]
    fn client_close_sends_close_notify_once() {
        let k = keys();
        let mut client = test_client(k, Vec::new());
        client.close();
        let out = client.transport.output.clone();
        assert_eq!(out.len(), 5 + 2 + 1 + 16);
        assert!(client.transport.closed);
        client.close();
        assert_eq!(client.transport.output.len(), out.len());
    }
    fn spki_rsa_parts(spki: &[u8]) -> (&[u8], &[u8]) {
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
                let mut k = 0;
                while k < n {
                    v = (v << 8) | d[*i] as usize;
                    *i += 1;
                    k += 1;
                }
                v
            };
            let val = &d[*i..*i + len];
            *i += len;
            (tag, val)
        }
        let mut i = 0usize;
        let (_t, top) = tlv(spki, &mut i);
        i = 0;
        let (_a, _alg) = tlv(top, &mut i);
        let (tag, bits) = tlv(top, &mut i);
        assert_eq!(tag, 0x03);
        i = 0;
        let (_t, inner) = tlv(&bits[1..], &mut i);
        i = 0;
        let (_t, n) = tlv(inner, &mut i);
        let (_t, e) = tlv(inner, &mut i);
        let n2 = if n.len() > 1 && n[0] == 0 { &n[1..] } else { n };
        let e2 = if e.len() > 1 && e[0] == 0 { &e[1..] } else { e };
        (n2, e2)
    }

    #[test]
    fn certificate_verify_sha384_schemes() {
        let mut transcript_hash = [0u8; 32];
        let mut i = 0usize;
        while i < 32 {
            transcript_hash[i] = i as u8;
            i += 1;
        }
        let p384_key = LeafKey::P384(*include_bytes!("testdata/p384_point.bin"));
        let p384_sig = include_bytes!("testdata/p384_cv_sig.der");
        assert!(verify_certificate_verify(
            &p384_key,
            SIG_ECDSA_SECP384R1_SHA384,
            p384_sig,
            &transcript_hash
        )
        .is_ok());
        assert!(verify_certificate_verify(
            &p384_key,
            SIG_ECDSA_SECP256R1_SHA256,
            p384_sig,
            &transcript_hash
        )
        .is_err());
        let mut bad_hash = transcript_hash;
        bad_hash[0] ^= 1;
        assert!(verify_certificate_verify(
            &p384_key,
            SIG_ECDSA_SECP384R1_SHA384,
            p384_sig,
            &bad_hash
        )
        .is_err());
        assert!(verify_certificate_verify(
            &p384_key,
            SIG_ECDSA_SECP384R1_SHA384,
            &p384_sig[..p384_sig.len() - 1],
            &transcript_hash
        )
        .is_err());

        let (n, e) = spki_rsa_parts(include_bytes!("testdata/rsa2048_spki.der"));
        let mut m = [0u8; 512];
        let mut ex = [0u8; 64];
        m[..n.len()].copy_from_slice(n);
        ex[..e.len()].copy_from_slice(e);
        let rsa_key = LeafKey::Rsa {
            modulus: m,
            mod_len: n.len(),
            exponent: ex,
            exp_len: e.len(),
        };
        let rsa_sig = include_bytes!("testdata/rsa2048_cv_pss_sha384.sig");
        assert!(verify_certificate_verify(
            &rsa_key,
            SIG_RSA_PSS_RSAE_SHA384,
            rsa_sig,
            &transcript_hash
        )
        .is_ok());
        assert!(verify_certificate_verify(
            &rsa_key,
            SIG_RSA_PSS_RSAE_SHA256,
            rsa_sig,
            &transcript_hash
        )
        .is_err());
        assert!(
            verify_certificate_verify(&rsa_key, SIG_RSA_PSS_RSAE_SHA384, rsa_sig, &bad_hash)
                .is_err()
        );
    }
}
