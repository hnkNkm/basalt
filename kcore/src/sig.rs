//! Signal-mask arithmetic for `SYS_SIGPROCMASK`.
//!
//! A process has ONE blocked mask (bit n = `common::SIG*` signal n); it is
//! what handler setup extends and `sigreturn` restores through
//! `SigFrame::old_mask`. This module only computes the new mask from
//! `SIG_BLOCK`/`SIG_UNBLOCK`/`SIG_SETMASK`, the current mask and a by-value
//! set; the kernel passes its supported-signal set in, so the policy
//! (`SIG_MASK`) stays in `kernel/src/process.rs` while the arithmetic is
//! host-tested here.
//!
//! Two rules: a bit naming no supported signal is an ERROR (strictness: a
//! mistyped mask must not be silently ignored), while SIGKILL and SIGSTOP --
//! supported but never blockable -- are silently removed from the applied set
//! (POSIX). SIGTSTP/SIGTTIN/SIGTTOU stay blockable.

use common::{SIGKILL, SIGSTOP, SIG_BLOCK, SIG_SETMASK, SIG_UNBLOCK};

/// Apply `how`/`set` to `current` and return the NEW mask. `None` (nothing is
/// applied) when `how` is not one of the three commands or `set` has a bit
/// outside `supported`; a SIGKILL bit inside `supported` is dropped instead.
/// `current` is assumed to be valid (the kernel keeps SIGKILL out of it).
pub fn apply(how: u64, current: u32, set: u64, supported: u32) -> Option<u32> {
    if how > SIG_SETMASK || set & !(supported as u64) != 0 {
        return None;
    }
    let set = set as u32 & supported & !((1u32 << SIGKILL) | (1u32 << SIGSTOP));
    Some(match how {
        SIG_BLOCK => current | set,
        SIG_UNBLOCK => current & !set,
        _ => set,
    })
}

#[cfg(test)]
mod tests {
    use super::apply;
    use common::{SIGCHLD, SIGINT, SIGKILL, SIGQUIT, SIGSTOP, SIGTERM, SIGTSTP, SIGUSR1, SIG_HUP};

    const HUP: u32 = 1 << SIG_HUP as u32;
    const USR1: u32 = 1 << SIGUSR1 as u32;
    const INT: u32 = 1 << SIGINT as u32;
    const QUIT: u32 = 1 << SIGQUIT as u32;
    const TERM: u32 = 1 << SIGTERM as u32;
    const CHLD: u32 = 1 << SIGCHLD as u32;
    const KILL: u32 = 1 << SIGKILL as u32;
    const STOP: u32 = 1 << SIGSTOP as u32;
    const TSTP: u32 = 1 << SIGTSTP as u32;
    const SUPPORTED: u32 = HUP | USR1 | INT | QUIT | TERM | CHLD | KILL | STOP | TSTP;

    #[test]
    fn block_and_unblock_are_set_operations() {
        assert_eq!(apply(0, 0, USR1 as u64, SUPPORTED), Some(USR1));
        assert_eq!(
            apply(0, USR1, (TERM | INT) as u64, SUPPORTED),
            Some(USR1 | TERM | INT)
        );
        assert_eq!(
            apply(1, USR1 | TERM | INT, (TERM | INT) as u64, SUPPORTED),
            Some(USR1)
        );
        // Unblocking something that was not blocked changes nothing.
        assert_eq!(apply(1, USR1, TERM as u64, SUPPORTED), Some(USR1));
    }

    #[test]
    fn setmask_replaces_and_block_with_zero_queries() {
        assert_eq!(apply(2, USR1 | INT, TERM as u64, SUPPORTED), Some(TERM));
        assert_eq!(apply(2, USR1 | INT, 0, SUPPORTED), Some(0));
        // SIG_BLOCK with an empty set is the query form: unchanged.
        assert_eq!(apply(0, USR1 | INT, 0, SUPPORTED), Some(USR1 | INT));
        assert_eq!(apply(1, 0, 0, SUPPORTED), Some(0));
    }

    #[test]
    fn sigkill_and_sigstop_are_dropped_from_every_applied_set() {
        assert_eq!(apply(0, 0, (KILL | STOP) as u64, SUPPORTED), Some(0));
        assert_eq!(
            apply(2, USR1, (KILL | STOP | TERM) as u64, SUPPORTED),
            Some(TERM)
        );
        // They are not errors: both are supported, just not blockable.
        assert_eq!(apply(1, 0, KILL as u64, SUPPORTED), Some(0));
        assert_eq!(apply(1, 0, STOP as u64, SUPPORTED), Some(0));
        // SIGTSTP-family signals stay blockable.
        assert_eq!(apply(0, 0, TSTP as u64, SUPPORTED), Some(TSTP));
    }

    #[test]
    fn bad_how_and_unsupported_bits_are_refused() {
        assert_eq!(apply(3, 0, 0, SUPPORTED), None);
        assert_eq!(apply(u64::MAX, 0, 0, SUPPORTED), None);
        // SIGQUIT (bit 3) is supported and blockable.
        assert_eq!(apply(0, 0, QUIT as u64, SUPPORTED), Some(QUIT));
        assert_eq!(apply(1, INT | QUIT, QUIT as u64, SUPPORTED), Some(INT));
        // Bit 4 names no supported signal.
        assert_eq!(apply(0, 0, 1 << 4, SUPPORTED), None);
        // SIGHUP is supported and blockable.
        assert_eq!(apply(0, 0, HUP as u64, SUPPORTED), Some(HUP));
        // Bits above 31 must not be truncated into a valid mask.
        assert_eq!(apply(0, 0, 1 << 40, SUPPORTED), None);
        // A refused call computes nothing, so the caller keeps its mask.
        assert_eq!(apply(0, USR1, 1 << 4, SUPPORTED), None);
    }
}
