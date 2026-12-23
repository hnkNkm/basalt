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

/// Capacity of a process name (`Process::comm`): 15 printable ASCII bytes and
/// a terminating NUL (Linux's 16-byte `comm`).
pub const COMM_MAX: usize = 16;

/// Derive a process name from the executable path: the component after the
/// last `/`, truncated to at most 15 bytes and sanitized to printable ASCII
/// without whitespace (bytes outside `0x21..=0x7e` become `_`), NUL-padded.
/// An empty basename becomes `?`.
pub fn comm_from_path(path: &str) -> [u8; COMM_MAX] {
    let mut out = [0u8; COMM_MAX];
    let base = path.rsplit('/').next().unwrap_or("");
    let mut n = 0usize;
    for &b in base.as_bytes() {
        if n == COMM_MAX - 1 {
            break;
        }
        out[n] = if (0x21..=0x7e).contains(&b) { b } else { b'_' };
        n += 1;
    }
    if n == 0 {
        out[0] = b'?';
    }
    out
}

/// The name stored by [`comm_from_path`] as a string (empty trailing bytes
/// after the NUL are ignored). Never fails: the kernel only stores the
/// sanitized ASCII form (an all-zero array yields `?`).
pub fn comm_str(comm: &[u8; COMM_MAX]) -> &str {
    let len = comm.iter().position(|&b| b == 0).unwrap_or(comm.len());
    if len == 0 {
        return "?";
    }
    core::str::from_utf8(&comm[..len]).unwrap_or("?")
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_parent_at_root_and_normalizes() {
        assert_eq!(resolve_path("/", "..").unwrap(), "/");
        assert_eq!(resolve_path("/a/b", "../../..").unwrap(), "/");
        assert_eq!(resolve_path("/a/b", "c/../d").unwrap(), "/a/b/d");
        assert_eq!(resolve_path("/", "//a///./b/").unwrap(), "/a/b");
        assert_eq!(resolve_path("/a", "/x/y").unwrap(), "/x/y");
        assert_eq!(resolve_path("/a/B", "C").unwrap(), "/a/B/C");
        assert_eq!(resolve_path("/", "a/..").unwrap(), "/");
    }

    #[test]
    fn keeps_case_and_drops_trailing_slash() {
        assert_eq!(resolve_path("/A", "b/").unwrap(), "/A/b");
        assert_eq!(resolve_path("/", "MiXeD.TxT").unwrap(), "/MiXeD.TxT");
    }

    #[test]
    fn cwd_boundary_is_255_bytes() {
        let ok = format!("/{}", "a".repeat(254));
        assert_eq!(ok.len(), CWD_MAX);
        assert!(Cwd::new(&ok).is_some());
        assert_eq!(Cwd::new(&ok).unwrap().as_str(), ok);

        let too_long = format!("/{}", "a".repeat(255));
        assert_eq!(too_long.len(), CWD_MAX + 1);
        assert!(Cwd::new(&too_long).is_none());
        assert!(Cwd::new("relative").is_none());
        assert!(Cwd::new("").is_none());
    }

    #[test]
    fn comm_is_basename_sanitized_and_truncated() {
        assert_eq!(comm_str(&comm_from_path("/bin/sh")), "sh");
        assert_eq!(comm_str(&comm_from_path("dir/prog.elf")), "prog.elf");
        assert_eq!(comm_str(&comm_from_path("/a/b/")), "?");
        assert_eq!(
            comm_str(&comm_from_path("bad name\t\x7f.elf")),
            "bad_name__.elf"
        );
        let long = comm_from_path("/very-long-program-name.elf");
        assert_eq!(comm_str(&long), "very-long-progr");
        assert_eq!(long[15], 0);
        assert_eq!(comm_str(&[0u8; COMM_MAX]), "?");
    }

    #[test]
    fn resolved_boundary_is_511_bytes() {
        let cwd = format!("/{}", "a".repeat(254)); // 255
        let rel = "b".repeat(255); // + '/' = 256 -> 511 total
        let r = resolve_path(&cwd, &rel).unwrap();
        assert_eq!(r.len(), RESOLVED_MAX);

        let rel2 = "b".repeat(256); // 512 result
        assert!(resolve_path(&cwd, &rel2).is_err());
    }
}
