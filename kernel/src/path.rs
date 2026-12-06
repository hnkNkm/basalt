//! Path resolution for the syscall layer and the per-process current
//! directory.
//!
//! `resolve_path` is the ONE place where a user path becomes a path the FAT
//! layer sees: it is joined onto the caller's current directory and
//! normalized purely lexically (`.` and empty components dropped, `..`
//! removes the previous component and stops at `/`), so `fat.rs` only ever
//! gets an absolute path without `.`/`..` and keeps refusing a raw `..`.
//! Because it is lexical, `a/../b` is `/b` even when `a` does not exist, and
//! case is kept as typed (the FAT lookup is case-insensitive).

use alloc::string::String;
use alloc::vec::Vec;
use common::CWD_MAX;

/// Longest result of `resolve_path`: a `CWD_MAX` cwd, `/`, and a 255-byte
/// relative path (the syscall layer's path limit is 256 bytes with the NUL).
/// Normalization only ever shortens the join, so this cannot be exceeded by
/// syscall input; in particular `/` + a 255-character name in the root (256
/// bytes, longer than `CWD_MAX`) resolves. Only `chdir` needs the stricter
/// `CWD_MAX` (`Cwd::new`).
pub const RESOLVED_MAX: usize = CWD_MAX + 1 + 255;

/// A process's current directory: an absolute normalized path of at most
/// `CWD_MAX` bytes. Plain `Copy` data, so `fork`/`spawn` copy it by value and
/// nothing is allocated.
#[derive(Clone, Copy)]
pub struct Cwd {
    buf: [u8; CWD_MAX],
    len: u8,
}

impl Cwd {
    /// `/`.
    pub const fn root() -> Cwd {
        let mut buf = [0u8; CWD_MAX];
        buf[0] = b'/';
        Cwd { buf, len: 1 }
    }

    /// Store an absolute path produced by `resolve_path` (so at most
    /// `CWD_MAX` bytes of valid UTF-8).
    pub fn new(abs: &str) -> Option<Cwd> {
        if !abs.starts_with('/') || abs.len() > CWD_MAX {
            return None;
        }
        let mut buf = [0u8; CWD_MAX];
        buf[..abs.len()].copy_from_slice(abs.as_bytes());
        Some(Cwd {
            buf,
            len: abs.len() as u8,
        })
    }

    pub fn as_str(&self) -> &str {
        // SAFETY: `buf[..len]` is only ever filled from a `&str` in `new` (or
        // is the constant "/").
        unsafe { core::str::from_utf8_unchecked(&self.buf[..self.len as usize]) }
    }
}

/// Join `path` onto `cwd` (unless `path` is absolute) and normalize it:
/// the result starts with `/`, has no `.`, `..`, empty or trailing-slash
/// components (`/` alone is the root), and is at most `RESOLVED_MAX` bytes,
/// else `Err`. `cwd` must itself be absolute and normalized.
pub fn resolve_path(cwd: &str, path: &str) -> Result<String, &'static str> {
    let mut comps: Vec<&str> = Vec::new();
    let base = if path.starts_with('/') { "" } else { cwd };
    for c in base.split('/').chain(path.split('/')) {
        match c {
            "" | "." => {}
            ".." => {
                comps.pop();
            }
            _ => comps.push(c),
        }
    }
    let mut out = String::new();
    if comps.is_empty() {
        out.push('/');
    }
    for c in &comps {
        out.push('/');
        out.push_str(c);
    }
    if out.len() > RESOLVED_MAX {
        return Err("path: too long");
    }
    Ok(out)
}
