//! Minimal no_std TLS 1.3 building blocks for basalt's user-space HTTP client.
//!
//! The crate contains only pure protocol and cryptography code: no syscalls,
//! no global state, no external dependencies. It is linked into `curl.elf`
//! only (never into the kernel) and can be tested on the host with
//! `scripts/unit.sh`.

#![cfg_attr(not(test), no_std)]

pub mod chacha20;
pub mod client;
pub mod p256;
pub mod p384;
pub mod rng;
pub mod roots;
pub mod rsa;
pub mod sha256;
pub mod sha512;
pub mod x25519;
pub mod x509;

pub use client::{TlsClient, TlsError, Transport};

/// Constant-time equality for equal-length byte slices.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Constant-time all-zero test.
pub fn ct_is_zero(a: &[u8]) -> bool {
    let mut acc = 0u8;
    for &b in a {
        acc |= b;
    }
    acc == 0
}
