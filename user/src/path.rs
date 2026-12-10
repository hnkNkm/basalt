//! Lexical absolute-path helper for the file tools.
//!
//! A [`Path`] is the normalized absolute form of a user path: relative input
//! is joined onto `getcwd`, `.`/empty components are dropped, `..` pops the
//! previous component (stopping at `/`), and the result has no trailing slash.
//! Everything is lexical: the helper never touches the filesystem beyond
//! `getcwd`, so a missing component still resolves. It is the same rule the
//! kernel applies to syscall paths, but kept in `ulib` (no `kcore` dependency).
//!
//! Paths are compared byte-for-byte (case is preserved, as the kernel keeps
//! it); this is enough for the "same file" and "dst inside src" checks the
//! tools need without an inode/stat identity API.

use common::CWD_MAX;
use core::ffi::CStr;

/// Longest normalized result: a `CWD_MAX` cwd, `/`, and a 255-byte relative
/// path (the kernel's syscall path limit is 256 bytes including the NUL).
pub const PATH_MAX: usize = CWD_MAX + 1 + 255;

/// A normalized absolute path, NUL-terminated for the syscall APIs.
#[derive(Clone, Copy)]
pub struct Path {
    buf: [u8; PATH_MAX + 1],
    len: usize,
}

impl Path {
    /// Resolve `input` against the current directory. `None` when `getcwd`
    /// fails or the normalized path exceeds [`PATH_MAX`].
    pub fn resolve(input: &[u8]) -> Option<Path> {
        let mut raw = [0u8; PATH_MAX];
        let n = if input.first() == Some(&b'/') {
            if input.len() > PATH_MAX {
                return None;
            }
            raw[..input.len()].copy_from_slice(input);
            input.len()
        } else {
            let mut cwd = [0u8; CWD_MAX + 1];
            let r = crate::getcwd(&mut cwd);
            if r < 0 {
                return None;
            }
            let cwd_len = r as usize;
            let total = cwd_len + 1 + input.len();
            if total > PATH_MAX {
                return None;
            }
            raw[..cwd_len].copy_from_slice(&cwd[..cwd_len]);
            raw[cwd_len] = b'/';
            raw[cwd_len + 1..total].copy_from_slice(input);
            total
        };
        Path::from_absolute(&raw[..n])
    }

    /// Resolve a NUL-terminated user path.
    pub fn from_cstr(p: &CStr) -> Option<Path> {
        Path::resolve(p.to_bytes())
    }

    /// The current directory as a [`Path`].
    pub fn cwd() -> Option<Path> {
        Path::resolve(b".")
    }

    fn from_absolute(raw: &[u8]) -> Option<Path> {
        let mut buf = [0u8; PATH_MAX + 1];
        buf[0] = b'/';
        let mut len = 1usize;
        let mut i = 0usize;
        while i < raw.len() {
            while i < raw.len() && raw[i] == b'/' {
                i += 1;
            }
            let start = i;
            while i < raw.len() && raw[i] != b'/' {
                i += 1;
            }
            let comp = &raw[start..i];
            if comp.is_empty() || comp == b"." {
                continue;
            }
            if comp == b".." {
                while len > 1 && buf[len - 1] != b'/' {
                    len -= 1;
                }
                if len > 1 {
                    len -= 1; // the separating slash
                }
                continue;
            }
            let need = if len > 1 { 1 + comp.len() } else { comp.len() };
            if len + need > PATH_MAX {
                return None;
            }
            if len > 1 {
                buf[len] = b'/';
                len += 1;
            }
            buf[len..len + comp.len()].copy_from_slice(comp);
            len += comp.len();
        }
        Some(Path { buf, len })
    }

    /// Append one relative component/path to this directory path.
    pub fn join(&self, name: &[u8]) -> Option<Path> {
        if name.is_empty() {
            return None;
        }
        if name.first() == Some(&b'/') {
            return Path::resolve(name);
        }
        let total = self.len + 1 + name.len();
        if total > PATH_MAX {
            return None;
        }
        let mut raw = [0u8; PATH_MAX];
        raw[..self.len].copy_from_slice(self.as_bytes());
        raw[self.len] = b'/';
        raw[self.len + 1..total].copy_from_slice(name);
        Path::from_absolute(&raw[..total])
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    pub fn as_cstr(&self) -> &CStr {
        // The buffer is NUL-terminated at `len` by construction.
        CStr::from_bytes_with_nul(&self.buf[..=self.len]).unwrap()
    }

    /// Last component; empty for `/`.
    pub fn basename(&self) -> &[u8] {
        if self.len <= 1 {
            return b"";
        }
        let mut i = self.len;
        while i > 0 && self.buf[i - 1] != b'/' {
            i -= 1;
        }
        &self.buf[i..self.len]
    }

    pub fn same(&self, other: &Path) -> bool {
        self.as_bytes() == other.as_bytes()
    }

    /// True when `other` is strictly below this path at a component boundary.
    pub fn is_ancestor_of(&self, other: &Path) -> bool {
        let a = self.as_bytes();
        let b = other.as_bytes();
        a.len() > 1 && b.len() > a.len() && b.starts_with(a) && b[a.len()] == b'/'
    }
}
