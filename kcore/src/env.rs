//! Per-process environment tables for the `SYS_ENV_*` ABI.
//!
//! An environment is a fixed-size table of `NAME=value` byte pairs: plain
//! `Copy` data with no allocation, stored in the process slot, copied by
//! `fork`/`spawn`, kept by `exec` and reset at teardown. The kernel itself
//! never READS it (policy lives in user space); it only stores and copies it
//! on behalf of the owning process.
//!
//! Semantics (strict, like `sigprocmask`: a mistyped name is an error, never
//! silently ignored):
//!
//! - a name is 1..=`ENV_NAME_MAX`-1 bytes, non-empty, and contains no `=`
//!   (the `NAME=value` dump format stays unambiguous);
//! - a value is 0..=`ENV_VALUE_MAX`-1 bytes; an EMPTY value means DELETE, so
//!   a stored entry always has a non-empty value;
//! - `set` on an existing name replaces its value in place (never moves the
//!   entry, so the enumeration order is stable);
//! - `set` of a NEW name fails when the table is full (the caller reports
//!   -1; no entry is evicted);
//! - `delete` fails when the name is not present;
//! - `entry(idx)` enumerates the used entries in SLOT order (insertion
//!   order; a replaced entry keeps its slot).

use common::{ENV_MAX, ENV_NAME_MAX, ENV_VALUE_MAX};

/// One table slot: `used` plus the name/value bytes and their lengths.
#[derive(Clone, Copy)]
struct EnvEntry {
    used: bool,
    name_len: u8,
    value_len: u8,
    name: [u8; ENV_NAME_MAX],
    value: [u8; ENV_VALUE_MAX],
}

impl EnvEntry {
    const EMPTY: EnvEntry = EnvEntry {
        used: false,
        name_len: 0,
        value_len: 0,
        name: [0; ENV_NAME_MAX],
        value: [0; ENV_VALUE_MAX],
    };
}

/// A process environment: `ENV_MAX` slots of `NAME=value` bytes.
#[derive(Clone, Copy)]
pub struct EnvTable {
    entries: [EnvEntry; ENV_MAX],
}

impl Default for EnvTable {
    fn default() -> EnvTable {
        EnvTable::new()
    }
}

impl EnvTable {
    /// An empty table (all-zero bytes, usable in a `const` initializer).
    pub const fn new() -> EnvTable {
        EnvTable {
            entries: [EnvEntry::EMPTY; ENV_MAX],
        }
    }

    /// The value stored under `name`, or `None`.
    pub fn get(&self, name: &[u8]) -> Option<&[u8]> {
        let i = self.find(name)?;
        let e = &self.entries[i];
        Some(&e.value[..e.value_len as usize])
    }

    /// Store `name` = `value` (an empty value DELETES the entry). False (and
    /// no change) for a malformed name, an over-long value, a delete of a
    /// missing name, or a new name while the table is full.
    pub fn set(&mut self, name: &[u8], value: &[u8]) -> bool {
        if !valid_name(name) || value.len() >= ENV_VALUE_MAX {
            return false;
        }
        match self.find(name) {
            Some(i) => {
                if value.is_empty() {
                    self.entries[i] = EnvEntry::EMPTY; // delete
                    return true;
                }
                let e = &mut self.entries[i];
                e.value = [0; ENV_VALUE_MAX];
                e.value[..value.len()].copy_from_slice(value);
                e.value_len = value.len() as u8;
                true
            }
            None => {
                if value.is_empty() {
                    return false; // deleting something that is not there
                }
                let Some(slot) = self.entries.iter().position(|e| !e.used) else {
                    return false; // table full
                };
                let e = &mut self.entries[slot];
                e.used = true;
                e.name = [0; ENV_NAME_MAX];
                e.name[..name.len()].copy_from_slice(name);
                e.name_len = name.len() as u8;
                e.value = [0; ENV_VALUE_MAX];
                e.value[..value.len()].copy_from_slice(value);
                e.value_len = value.len() as u8;
                true
            }
        }
    }

    /// Delete `name`; false when it is not present (the kernel reports -1,
    /// the same strictness as a bad name).
    pub fn delete(&mut self, name: &[u8]) -> bool {
        match self.find(name) {
            Some(i) => {
                self.entries[i] = EnvEntry::EMPTY;
                true
            }
            None => false,
        }
    }

    /// The idx-th used entry in slot order: `(name, value)`, or `None` past
    /// the end (the `SYS_ENV_DUMP` terminator).
    pub fn entry(&self, idx: usize) -> Option<(&[u8], &[u8])> {
        if idx >= self.count() {
            return None;
        }
        let mut seen = 0usize;
        for e in &self.entries {
            if !e.used {
                continue;
            }
            if seen == idx {
                return Some((
                    &e.name[..e.name_len as usize],
                    &e.value[..e.value_len as usize],
                ));
            }
            seen += 1;
        }
        None
    }

    /// Number of used entries.
    pub fn count(&self) -> usize {
        self.entries.iter().filter(|e| e.used).count()
    }

    /// The slot of `name`, or `None`.
    fn find(&self, name: &[u8]) -> Option<usize> {
        self.entries
            .iter()
            .position(|e| e.used && &e.name[..e.name_len as usize] == name)
    }
}

/// A storable name: non-empty, under the buffer size, no `=` byte.
fn valid_name(name: &[u8]) -> bool {
    !name.is_empty() && name.len() < ENV_NAME_MAX && !name.contains(&b'=')
}

#[cfg(test)]
mod tests {
    use super::EnvTable;

    #[test]
    fn set_get_replace_and_delete() {
        let mut t = EnvTable::new();
        assert_eq!(t.get(b"HOME"), None);
        assert!(t.set(b"HOME", b"/"));
        assert_eq!(t.get(b"HOME"), Some(&b"/"[..]));
        // Replace keeps the entry in its slot (order stays).
        assert!(t.set(b"HOME", b"/tmp"));
        assert_eq!(t.get(b"HOME"), Some(&b"/tmp"[..]));
        assert_eq!(t.count(), 1);
        // An empty value deletes.
        assert!(t.set(b"HOME", b""));
        assert_eq!(t.get(b"HOME"), None);
        assert_eq!(t.count(), 0);
        // Deleting a missing name is an error.
        assert!(!t.set(b"HOME", b""));
    }

    #[test]
    fn bad_names_and_oversize_values_are_refused() {
        let mut t = EnvTable::new();
        assert!(!t.set(b"", b"v")); // empty
        assert!(!t.set(b"A=B", b"v")); // '=' keeps the dump format unambiguous
        let long_name = [b'n'; 32];
        assert!(!t.set(&long_name, b"v")); // 32 == ENV_NAME_MAX: no NUL room
        let ok_name = [b'n'; 31];
        assert!(t.set(&ok_name, b"v"));
        let long_value = [b'v'; 256];
        assert!(!t.set(b"N", &long_value)); // 256 == ENV_VALUE_MAX
        let ok_value = [b'v'; 255];
        assert!(t.set(b"N", &ok_value));
        // The refusals changed nothing.
        assert_eq!(t.count(), 2);
    }

    #[test]
    fn full_table_refuses_new_names_but_replaces_old_ones() {
        let mut t = EnvTable::new();
        for i in 0..16u8 {
            let name = [0x41 + i; 1];
            assert!(t.set(&name, &[b'0' + i]));
        }
        assert_eq!(t.count(), 16);
        assert!(!t.set(b"Z", b"v")); // table full, nothing evicted
        assert!(t.set(b"A", b"x")); // replacement still works
        assert_eq!(t.get(b"A"), Some(&b"x"[..]));
        assert_eq!(t.count(), 16);
        assert!(t.set(b"A", b"")); // free a slot again
        assert!(t.set(b"Z", b"v"));
    }

    #[test]
    fn entry_enumerates_in_slot_order_and_ends() {
        let mut t = EnvTable::new();
        assert!(t.set(b"B", b"2"));
        assert!(t.set(b"A", b"1"));
        assert!(t.set(b"C", b"3"));
        // A replacement keeps the slot: B stays first.
        assert!(t.set(b"B", b"two"));
        assert_eq!(t.entry(0), Some((&b"B"[..], &b"two"[..])));
        assert_eq!(t.entry(1), Some((&b"A"[..], &b"1"[..])));
        assert_eq!(t.entry(2), Some((&b"C"[..], &b"3"[..])));
        assert_eq!(t.entry(3), None);
        // Deletion compacts the enumeration, not the slots.
        assert!(t.delete(b"A"));
        assert_eq!(t.entry(0), Some((&b"B"[..], &b"two"[..])));
        assert_eq!(t.entry(1), Some((&b"C"[..], &b"3"[..])));
        assert_eq!(t.entry(2), None);
        // A later insert reuses the freed slot and lands in its position.
        assert!(t.set(b"D", b"4"));
        assert_eq!(t.entry(1), Some((&b"D"[..], &b"4"[..])));
    }

    #[test]
    fn copy_duplicates_the_whole_table() {
        let mut t = EnvTable::new();
        assert!(t.set(b"PATH", b"/bin"));
        assert!(t.set(b"TERM", b"term1"));
        let c = t; // plain Copy: the fork/spawn semantics
        assert_eq!(c.get(b"PATH"), Some(&b"/bin"[..]));
        assert_eq!(c.get(b"TERM"), Some(&b"term1"[..]));
        assert_eq!(c.count(), 2);
        let mut m = c;
        assert!(m.set(b"TERM", b"changed"));
        // The copy is independent: values differ after the mutation.
        assert_eq!(c.get(b"TERM"), Some(&b"term1"[..]));
        assert_eq!(m.get(b"TERM"), Some(&b"changed"[..]));
    }
}
