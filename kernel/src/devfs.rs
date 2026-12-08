//! `/dev`: the three device nodes. `null` (read EOF, writes discarded), `zero`
//! (reads zero-fill, writes discarded) and `tty` (a NEW per-open console handle:
//! reads pull from the keyboard ring behind the same foreground/SIGTTIN gate as
//! fd 0, writes go through the console byte sink). No state, no allocation on
//! I/O. `stat` is size 0 / `KIND_FILE`; entries cannot be created or removed.
//! `O_CREAT`/`O_TRUNC`/`O_APPEND` on a device are accepted and ignored: the
//! node always exists and has no content or position to truncate/append.

use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DevId {
    Null,
    Zero,
    Tty,
}

/// The directory listing (`ls /dev` order).
pub fn list() -> Vec<(String, u32, bool)> {
    ["null", "zero", "tty"]
        .iter()
        .map(|name| (String::from(*name), 0, false))
        .collect()
}

/// The device named by a mount-relative component (the VFS passes `"/null"`;
/// the mount point itself becomes `"/"` and is handled by the VFS as a dir).
pub fn lookup(name: &str) -> Option<DevId> {
    match name {
        "null" => Some(DevId::Null),
        "zero" => Some(DevId::Zero),
        "tty" => Some(DevId::Tty),
        _ => None,
    }
}

/// A read handler. `tty` pulls what is ready; the fd layer checked
/// `keyboard::input_ready` and reports `Wait::Stdin` when nothing is queued.
pub fn read(id: DevId, dst: &mut [u8]) -> Result<usize, &'static str> {
    match id {
        DevId::Null => Ok(0),
        DevId::Zero => {
            dst.fill(0);
            Ok(dst.len())
        }
        DevId::Tty => {
            let mut n = 0;
            while n < dst.len() {
                let Some(b) = crate::keyboard::pop() else {
                    break;
                };
                dst[n] = b;
                n += 1;
                if b == b'\n' || b == crate::keyboard::CTRL_C {
                    break;
                }
            }
            Ok(n)
        }
    }
}

/// A write handler. `tty` echoes through the console sink; the syscall layer
/// bounds the call like stdout (`is_console`).
pub fn write(id: DevId, src: &[u8]) -> Result<usize, &'static str> {
    match id {
        DevId::Null | DevId::Zero => Ok(src.len()),
        DevId::Tty => {
            crate::fd::print_bytes(src);
            Ok(src.len())
        }
    }
}
