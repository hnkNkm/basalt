//! Lexical absolute-path helper for the file tools.
//!
//! A [`Path`] is the normalized absolute form of a user path: relative input
//! is joined onto `getcwd`, `.`/empty components are dropped, `..` pops the
//! previous component (stopping at `/`), and the result has no trailing slash.
//! Everything is lexical: the helper never touches the filesystem beyond
//! `getcwd`, so a missing component still resolves. It is the same rule the
//! kernel applies to syscall paths, but kept in `ulib` (no `kcore` dependency).
//!
//! Comparisons are mount-aware. The FAT root is case-insensitive, so two
//! paths outside the case-sensitive mounts `/tmp`, `/proc` and `/dev` are
//! compared with ASCII case folding; a path under any of those mounts (or a
//! pair where either side is) is compared byte-exactly. This catches
//! `cp a A` on FAT without rejecting the distinct `/tmp/a` and `/tmp/A`.
//! The check is still lexical (no inode/stat identity API).

use common::CWD_MAX;
use core::ffi::CStr;

/// Longest normalized result: a `CWD_MAX` cwd, `/`, and a 255-byte relative
/// path. The kernel's syscall path input is 256 bytes including the NUL, so
/// a normalized result longer than 255 bytes is rejected by the syscall as
/// "not found"; tools report that instead of crashing.
pub const PATH_MAX: usize = CWD_MAX + 1 + 255;

/// Maximum user-path input accepted by the kernel syscalls (excluding NUL).
/// A top-level original argument is always within this; recursive children
/// are checked before being passed as absolute paths.
pub const SYSCALL_PATH_MAX: usize = 255;

/// Mounts whose namespaces are case-sensitive. `/` (FAT) is the fallback.
const CASE_SENSITIVE_MOUNTS: [&[u8]; 3] = [b"/tmp", b"/proc", b"/dev"];

fn eq_ascii(a: &[u8], b: &[u8], fold_case: bool) -> bool {
    if a.len() != b.len() {
        return false;
    }
    if !fold_case {
        return a == b;
    }
    a.iter().zip(b).all(|(&x, &y)| x.eq_ignore_ascii_case(&y))
}

/// A normalized absolute path, NUL-terminated for the syscall APIs.
#[derive(Clone, Copy)]
pub struct Path {
    buf: [u8; PATH_MAX + 1],
    len: usize,
}

/// Join an existing user destination argument with `name` without normalizing
/// the user's string: the kernel resolves the result against its cwd. This
/// keeps `cp file dir`/`mv file dir` working when the cwd is deeper than
/// the 255-byte syscall input; returns `None` when the result is too long.
pub fn join_user_arg<'a>(
    dst: &CStr,
    name: &[u8],
    buf: &'a mut [u8; SYSCALL_PATH_MAX + 1],
) -> Option<&'a CStr> {
    if name.is_empty() {
        return None;
    }
    let d = dst.to_bytes();
    let total = d.len() + 1 + name.len();
    if total > SYSCALL_PATH_MAX {
        return None;
    }
    buf[..d.len()].copy_from_slice(d);
    buf[d.len()] = b'/';
    buf[d.len() + 1..total].copy_from_slice(name);
    buf[total] = 0;
    CStr::from_bytes_with_nul(&buf[..=total]).ok()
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

    /// True when this path is `mount` or below it at a component boundary.
    pub fn is_under(&self, mount: &[u8]) -> bool {
        let p = self.as_bytes();
        p == mount || (p.len() > mount.len() && p.starts_with(mount) && p[mount.len()] == b'/')
    }

    /// True when this path lives in a case-sensitive mount namespace.
    pub fn is_case_sensitive(&self) -> bool {
        CASE_SENSITIVE_MOUNTS
            .iter()
            .any(|mount| self.is_under(mount))
    }

    /// Same filesystem entry under the lexical/mount-aware rule.
    pub fn same(&self, other: &Path) -> bool {
        let fold_case = !self.is_case_sensitive() && !other.is_case_sensitive();
        eq_ascii(self.as_bytes(), other.as_bytes(), fold_case)
    }

    /// True when `other` is strictly below this path at a component boundary.
    pub fn is_ancestor_of(&self, other: &Path) -> bool {
        let a = self.as_bytes();
        let b = other.as_bytes();
        if a.len() <= 1 || b.len() <= a.len() || b[a.len()] != b'/' {
            return false;
        }
        let fold_case = !self.is_case_sensitive() && !other.is_case_sensitive();
        eq_ascii(a, &b[..a.len()], fold_case)
    }
}
