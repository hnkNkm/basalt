//! Shared atomic file write helper for user programs.
//!
//! An [`AtomicFile`] opens a temp file in the SAME directory as the target,
//! streams data through [`AtomicFile::fd`], then `commit` closes/commits it,
//! `sync`s, `rename(..., RENAME_REPLACE)`s it over the target, and `sync`s
//! again. On any failure (or [`AtomicFile::abort`]/drop before `commit`) the
//! temp is unlinked and the old target is left untouched.
//!
//! Temp naming rules (bounded, no heap, no allocation):
//! - The temp lives in the target's directory (same prefix, same basename
//!   slot), so FAT's same-directory rename works and `rename` replaces only
//!   the target.
//! - Preferred name: `<basename>.tmp` when the component is <= 63 bytes (the
//!   tmpfs `NAME_MAX`) and the whole path <= 255 bytes (the kernel syscall
//!   path limit).
//! - Otherwise the basename is truncated on a UTF-8 boundary and the temp is
//!   `<truncated-basename>~<8 hex FNV-1a of the target path>.tmp`, keeping
//!   the component <= 63 bytes and the path <= 255 bytes. The hash keeps two
//!   long names in the same directory from sharing a temp.
//! - An existing temp is opened with `O_WRONLY | O_CREAT | O_TRUNC`, so a
//!   leftover from a crash is overwritten, never appended to.

use crate::path::SYSCALL_PATH_MAX;
use crate::{
    close, hold_mark, open_cstr, rename, sync, unlink, O_CREAT, O_TRUNC, O_WRONLY, RENAME_REPLACE,
};
use core::ffi::CStr;

/// tmpfs component limit (`kcore::tmpfs::NAME_MAX`); temp components are kept
/// at or below it so the helper works on every writable mount.
const COMPONENT_MAX: usize = 63;
/// Preferred suffix: `<basename>.tmp`.
const SHORT_SUFFIX: &[u8] = b".tmp";
/// Hashed suffix: `~` + 8 hex digits + `.tmp`.
const HASH_SUFFIX_LEN: usize = 13;

/// Open atomic-write handle for one target path.
pub struct AtomicFile {
    fd: u64,
    temp: [u8; SYSCALL_PATH_MAX + 1],
    temp_len: usize,
    finished: bool,
}

fn fnv1a(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in bytes {
        h = (h ^ b as u32).wrapping_mul(0x0100_0193);
    }
    h
}

/// Largest prefix of valid UTF-8 `s` that is at most `max` bytes.
fn utf8_prefix_len(s: &[u8], max: usize) -> usize {
    if s.len() <= max {
        return s.len();
    }
    let mut n = max;
    while n > 0 && (s[n] & 0xc0) == 0x80 {
        n -= 1;
    }
    n
}

/// Fill `out` with the temp path for `target` (NUL-terminated) and return its
/// length without the NUL.
fn build_temp(target: &[u8], out: &mut [u8; SYSCALL_PATH_MAX + 1]) -> Option<usize> {
    if target.is_empty() || target.len() > SYSCALL_PATH_MAX {
        return None;
    }
    let slash = target.iter().rposition(|&b| b == b'/');
    let (prefix_len, base) = match slash {
        Some(p) => (p + 1, &target[p + 1..]),
        None => (0, target),
    };
    if base.is_empty() || base == b"." || base == b".." {
        return None;
    }
    if base.len() + SHORT_SUFFIX.len() <= COMPONENT_MAX
        && prefix_len + base.len() + SHORT_SUFFIX.len() <= SYSCALL_PATH_MAX
    {
        let total = prefix_len + base.len() + SHORT_SUFFIX.len();
        out[..prefix_len].copy_from_slice(&target[..prefix_len]);
        out[prefix_len..prefix_len + base.len()].copy_from_slice(base);
        out[prefix_len + base.len()..total].copy_from_slice(SHORT_SUFFIX);
        out[total] = 0;
        return Some(total);
    }
    // Hashed fallback: "~" + 8 lowercase hex + ".tmp".
    let h = fnv1a(target);
    let mut suffix = [0u8; HASH_SUFFIX_LEN];
    const HEX: &[u8; 16] = b"0123456789abcdef";
    suffix[0] = b'~';
    for i in 0..8 {
        suffix[1 + i] = HEX[((h >> (28 - 4 * i)) & 0xf) as usize];
    }
    suffix[9..13].copy_from_slice(b".tmp");
    let avail_comp = COMPONENT_MAX.checked_sub(HASH_SUFFIX_LEN)?;
    let avail_path = SYSCALL_PATH_MAX.checked_sub(prefix_len + HASH_SUFFIX_LEN)?;
    let max_base = avail_comp.min(avail_path);
    if max_base == 0 {
        return None;
    }
    let keep = utf8_prefix_len(base, max_base);
    if keep == 0 {
        return None;
    }
    let total = prefix_len + keep + HASH_SUFFIX_LEN;
    out[..prefix_len].copy_from_slice(&target[..prefix_len]);
    out[prefix_len..prefix_len + keep].copy_from_slice(&base[..keep]);
    out[prefix_len + keep..total].copy_from_slice(&suffix);
    out[total] = 0;
    Some(total)
}

impl AtomicFile {
    /// Create/open the temp file for `target` (truncating any leftover temp)
    /// and return the handle. The target itself is not touched until `commit`.
    pub fn create(target: &CStr) -> Result<AtomicFile, &'static str> {
        let mut temp = [0u8; SYSCALL_PATH_MAX + 1];
        let temp_len = build_temp(target.to_bytes(), &mut temp).ok_or("path too long")?;
        let temp_c = unsafe {
            // SAFETY: build_temp NUL-terminated the buffer at `temp_len` and
            // the bytes before it contain no interior NUL (the input CStr had
            // none and the inserted suffix is ASCII).
            CStr::from_bytes_with_nul_unchecked(&temp[..=temp_len])
        };
        let fd = open_cstr(temp_c, O_WRONLY | O_CREAT | O_TRUNC);
        if fd < 0 {
            return Err("cannot create temp file");
        }
        Ok(AtomicFile {
            fd: fd as u64,
            temp,
            temp_len,
            finished: false,
        })
    }

    /// Descriptor to write the new contents to.
    pub fn fd(&self) -> u64 {
        self.fd
    }

    /// Temp path (for diagnostics/tests).
    pub fn temp_path(&self) -> &CStr {
        unsafe {
            // SAFETY: NUL-terminated by build_temp at `temp_len`.
            CStr::from_bytes_with_nul_unchecked(&self.temp[..=self.temp_len])
        }
    }

    /// Close the fd (when `close_fd`), unlink the temp and sync best-effort.
    /// Idempotent.
    fn discard(&mut self, close_fd: bool) {
        if self.finished {
            return;
        }
        if close_fd {
            let _ = close(self.fd);
        }
        {
            let tc = unsafe {
                // SAFETY: NUL-terminated by build_temp at `temp_len`.
                CStr::from_bytes_with_nul_unchecked(&self.temp[..=self.temp_len])
            };
            let _ = unlink(tc);
        }
        let _ = sync();
        self.finished = true;
    }

    /// Abort without replacing the target: close, unlink the temp, sync.
    pub fn abort(mut self) {
        self.discard(true);
    }

    /// Commit: close the temp (which commits FAT metadata), sync, atomically
    /// rename it over `target` with `RENAME_REPLACE`, and sync again. On any
    /// failure the temp is removed and the old target is preserved (unless
    /// the failure is the final sync after a successful rename).
    pub fn commit(mut self, target: &CStr) -> Result<(), &'static str> {
        if self.finished {
            return Err("atomic file already finished");
        }
        if close(self.fd) != 0 {
            self.discard(false);
            return Err("cannot close temp file");
        }
        if sync() != 0 {
            self.discard(false);
            return Err("cannot sync temp file");
        }
        hold_mark("atomic: temp-synced");
        let renamed = {
            let tc = unsafe {
                // SAFETY: NUL-terminated by build_temp at `temp_len`.
                CStr::from_bytes_with_nul_unchecked(&self.temp[..=self.temp_len])
            };
            rename(tc, target, RENAME_REPLACE) == 0
        };
        if !renamed {
            self.discard(false);
            return Err("cannot rename temp file");
        }
        self.finished = true;
        hold_mark("atomic: renamed");
        if sync() != 0 {
            return Err("cannot sync target file");
        }
        Ok(())
    }
}

impl Drop for AtomicFile {
    fn drop(&mut self) {
        self.discard(true);
    }
}
