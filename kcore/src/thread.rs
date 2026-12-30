//! Pure thread/futex argument validation and exit-status policy (P15).
//!
//! The kernel keeps the thread/process tables; this module only holds the
//! host-testable rules: clone/TLS/futex address validation, futex word
//! comparison, and which exit code a process reports when it has threads.
//! No hardware, locks or scheduler state.

use common::{FUTEX_TIMEOUT, FUTEX_WAIT, FUTEX_WAKE, USER_TOP};

/// `clone(entry, arg, stack_top)`: the entry and stack must be canonical user
/// addresses; the stack top must be 16-byte aligned with room for a frame
/// (at least 16 bytes below `USER_TOP`).
pub fn clone_args_valid(entry: u64, stack_top: u64) -> bool {
    entry != 0 && entry < USER_TOP && (16..USER_TOP).contains(&stack_top) && stack_top & 0xf == 0
}

/// `set_tls(base)`: the FS base must be a canonical user address (0 clears
/// it). Kernel addresses are rejected so a user `fs:` access can never alias
/// the kernel half.
pub fn tls_base_valid(base: u64) -> bool {
    base < USER_TOP
}

/// `futex` operation is `FUTEX_WAIT` or `FUTEX_WAKE`.
pub fn futex_op_valid(op: u64) -> bool {
    op == FUTEX_WAIT || op == FUTEX_WAKE
}

/// A futex word must be a canonical user address whose 4 bytes lie within
/// one page (the physical key is computed from one page translation).
pub fn futex_addr_valid(addr: u64) -> bool {
    addr < USER_TOP && (addr & 0xfff) <= 0xffc
}

/// Compare the 4 little-endian bytes at a futex word with `expected`.
/// `None` when the slice is short or `expected` does not fit in 32 bits.
pub fn futex_word_matches(bytes: &[u8], expected: u64) -> Option<bool> {
    if bytes.len() < 4 || expected > u32::MAX as u64 {
        return None;
    }
    let word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    Some(word == expected as u32)
}

/// Exit status recorded for a process when its last thread exits: an
/// `exit_group` (or process-fatal default signal) code wins over the last
/// thread's own `exit` code.
pub fn process_exit_code(group_exit: bool, group_code: u64, thread_code: u64) -> u64 {
    if group_exit {
        group_code
    } else {
        thread_code
    }
}

/// `FUTEX_WAIT` result for a completed wait (kept here so the ABI value has
/// one host-tested definition).
pub const FUTEX_WAIT_TIMEOUT: u64 = FUTEX_TIMEOUT as u64;

#[cfg(test)]
mod tests {
    use super::*;
    use common::PAGE_SIZE;

    #[test]
    fn clone_arguments_require_user_entry_and_aligned_stack() {
        assert!(clone_args_valid(0x400000, 0x7fffd000));
        assert!(clone_args_valid(1, 16));
        assert!(!clone_args_valid(0, 0x7fffd000));
        assert!(!clone_args_valid(USER_TOP, 0x7fffd000));
        assert!(!clone_args_valid(0x400000, USER_TOP));
        assert!(!clone_args_valid(0x400000, 0x7fffd008));
        assert!(!clone_args_valid(0x400000, 0));
        assert!(!clone_args_valid(0x400000, 8));
    }

    #[test]
    fn tls_base_must_be_user_address() {
        assert!(tls_base_valid(0));
        assert!(tls_base_valid(0x400000));
        assert!(tls_base_valid(USER_TOP - 1));
        assert!(!tls_base_valid(USER_TOP));
        assert!(!tls_base_valid(u64::MAX));
    }

    #[test]
    fn futex_ops_and_addresses_are_validated() {
        assert!(futex_op_valid(FUTEX_WAIT));
        assert!(futex_op_valid(FUTEX_WAKE));
        assert!(!futex_op_valid(2));
        assert!(!futex_op_valid(u64::MAX));
        assert!(futex_addr_valid(0x1000));
        assert!(futex_addr_valid(0x1ffc));
        assert!(!futex_addr_valid(0x1ffd));
        assert!(!futex_addr_valid(0x1fff));
        assert!(!futex_addr_valid(USER_TOP));
        assert!(!futex_addr_valid(USER_TOP - 2));
        assert!(futex_addr_valid(PAGE_SIZE - 4));
    }

    #[test]
    fn futex_word_compare_is_little_endian_and_bounded() {
        assert_eq!(futex_word_matches(&[0, 0, 0, 0], 0), Some(true));
        assert_eq!(futex_word_matches(&[1, 0, 0, 0], 1), Some(true));
        assert_eq!(futex_word_matches(&[1, 0, 0, 0], 2), Some(false));
        assert_eq!(futex_word_matches(&[0, 0, 0, 1], 0x0100_0000), Some(true));
        assert_eq!(futex_word_matches(&[0, 0, 0], 0), None);
        assert_eq!(futex_word_matches(&[0, 0, 0, 0], 1 << 32), None);
    }

    #[test]
    fn group_exit_code_wins_over_last_thread_code() {
        assert_eq!(process_exit_code(false, 42, 9), 9);
        assert_eq!(process_exit_code(true, 42, 9), 42);
        assert_eq!(process_exit_code(true, 0, 9), 0);
        assert_eq!(FUTEX_WAIT_TIMEOUT, u64::MAX - 1);
    }
}
