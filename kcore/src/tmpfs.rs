//! Pure tmpfs policy: names, page counts and the no-hole/limit write rule.
//!
//! The kernel's tmpfs keeps file data in frames and owns the inode table; only
//! the decisions that can be tested on the host live here. A name is a
//! non-empty UTF-8 string of at most 63 bytes with no `/`, no control
//! characters and neither `.` nor `..`. Every file is limited to
//! `MAX_PAGES * PAGE_SIZE` bytes (256 KiB). A write starts at `off <= size`
//! (no holes) and may extend the file up to the page limit.

use common::PAGE_SIZE;

/// Longest accepted tmpfs name in bytes.
pub const NAME_MAX: usize = 63;
/// Pages (and therefore frames) one tmpfs file may own.
pub const MAX_PAGES: usize = 64;
/// Bytes one tmpfs file may hold.
pub const FILE_MAX: u64 = MAX_PAGES as u64 * PAGE_SIZE;

/// Is `name` a storable tmpfs file/directory name? Case is preserved; `/`,
/// control characters, `.`, `..`, the empty string and non-UTF-8 are refused.
pub fn valid_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= NAME_MAX
        && name != b"."
        && name != b".."
        && core::str::from_utf8(name).is_ok()
        && !name.iter().any(|b| *b < 0x20 || *b == 0x7f || *b == b'/')
}

/// Pages needed to hold `size` bytes (0 for an empty file).
pub fn pages_for(size: u64) -> usize {
    size.div_ceil(PAGE_SIZE) as usize
}

/// How many bytes of a `len`-byte write at `off` may land in one file under
/// the page limit, ignoring allocation failures. The caller has already
/// checked `off <= size`; a zero result means the file is at its limit.
pub fn write_capacity(off: u64, len: usize, page_limit: usize) -> usize {
    let max = page_limit as u64 * PAGE_SIZE;
    let room = max.saturating_sub(off);
    core::cmp::min(len as u64, room) as usize
}

#[cfg(test)]
mod tests {
    use super::{pages_for, valid_name, write_capacity, FILE_MAX, NAME_MAX};

    #[test]
    fn names_are_utf8_single_components() {
        assert!(valid_name(b"a"));
        assert!(valid_name("héllo".as_bytes()));
        assert!(valid_name(&[b'x'; NAME_MAX]));
        assert!(!valid_name(&[b'x'; NAME_MAX + 1]));
        assert!(!valid_name(b""));
        assert!(!valid_name(b"."));
        assert!(!valid_name(b".."));
        assert!(!valid_name(b"a/b"));
        assert!(!valid_name(b"a\x01b"));
        assert!(!valid_name(b"a\x7fb"));
        assert!(!valid_name(&[0xff]));
        // Case is preserved (the VFS mount match is the case-sensitive part).
        assert!(valid_name(b"Aa"));
    }

    #[test]
    fn page_math_and_write_limit() {
        assert_eq!(pages_for(0), 0);
        assert_eq!(pages_for(1), 1);
        assert_eq!(pages_for(4096), 1);
        assert_eq!(pages_for(4097), 2);
        assert_eq!(pages_for(FILE_MAX), 64);
        assert_eq!(write_capacity(0, 10, 64), 10);
        assert_eq!(write_capacity(FILE_MAX - 4, 10, 64), 4);
        assert_eq!(write_capacity(FILE_MAX, 10, 64), 0);
        assert_eq!(write_capacity(FILE_MAX + 5, 10, 64), 0);
        assert_eq!(write_capacity(0, usize::MAX, 1), 4096);
    }
}
