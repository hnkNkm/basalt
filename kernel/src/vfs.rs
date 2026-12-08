//! Virtual filesystem: the mount table and backend dispatch.
//!
//! One console, one root: `vfs::init` mounts the FAT volume at `/` (step 5
//! adds devfs/tmpfs/procfs). A mount path is a normalized absolute `&'static
//! str`; lookups take the LONGEST matching mount (`kcore::vfs::find`, boundary
//! at `/`, case-sensitive) and pass the backend a mount-relative absolute path
//! (`"/"` for the mount point itself, otherwise `"/name"`). Syscalls hand in
//! normalized absolute paths from `kcore::path::resolve_path`; the kernel
//! shell and `run` also hand in root-relative names, which are prefixed with
//! one `/` without lexical processing (so FAT keeps refusing `..` exactly as
//! before).
//!
//! Everything here runs under the BKL in syscall/termination context. The
//! backend's per-open handle lives in `VfsFile`; the per-descriptor position,
//! direction and append flag are VFS policy. `fd.rs` no longer knows any
//! filesystem: its `FileKind::File` holds a `VfsFile`, and the last-reference
//! drop calls `VfsFile::commit` then `VfsFile::close` (invariants 11/12 keep
//! their FAT ordering inside the backend). Mount points are directories:
//! `lookup` reports `(0, true)`, `open` is `IsDir`, `list` lists the backend
//! root plus direct child mounts (sorted, shadowing a same-named backend
//! entry), and `unlink`/`mkdir`/`rmdir` on a mount point fail before reaching
//! a backend.
//!
//! Step 4 has only `Fs::Fat`, so the mount table contributes no listing
//! entries and every path, size and byte stream is unchanged.

use crate::fat;
use alloc::string::String;
use alloc::vec::Vec;
use common::{SEEK_CUR, SEEK_END, SEEK_SET};
use kcore::path::RESOLVED_MAX;

/// Most simultaneous mounts (root + step 5's dev/tmp/proc + slack).
pub const MAX_MOUNTS: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fs {
    Fat,
}

#[derive(Clone, Copy)]
struct Mount {
    path: &'static str,
    fs: Fs,
}

static mut MOUNTS: [Option<Mount>; MAX_MOUNTS] = [None; MAX_MOUNTS];

/// SAFETY: every access is under the BKL; the table is filled at boot and
/// only ever read afterwards. No plain reference to the static is kept.
#[allow(clippy::deref_addrof)] // static-mut accessor uses &raw, never a plain reference
fn mounts() -> &'static mut [Option<Mount>; MAX_MOUNTS] {
    unsafe { &mut *(&raw mut MOUNTS) }
}

fn mount_count() -> usize {
    let ms = mounts();
    let mut n = 0;
    while n < MAX_MOUNTS && ms[n].is_some() {
        n += 1;
    }
    n
}

fn mount(path: &'static str, fs: Fs) {
    let ms = mounts();
    for slot in ms.iter_mut() {
        if slot.is_none() {
            *slot = Some(Mount { path, fs });
            return;
        }
    }
    panic!("vfs: mount table full");
}

/// Mount the FAT volume at `/` when the disk carries one. The only caller is
/// `main`, before the first prompt; it is also the only boot-time FAT call.
pub fn init() {
    fat::init();
    if fat::mounted() {
        mount("/", Fs::Fat);
    }
}

/// Is a filesystem mounted at the root (the kernel shell and `run` need it)?
pub fn has_root() -> bool {
    mount_at("/").is_some()
}

/// The filesystem mounted exactly at `path` (`/` included), if any.
fn mount_at(path: &str) -> Option<Fs> {
    let mut ib = [0u8; RESOLVED_MAX];
    let abs = abs_path(path, &mut ib)?;
    let ms = mounts();
    for m in ms.iter().flatten() {
        if m.path == abs {
            return Some(m.fs);
        }
    }
    None
}

/// `path` as a normalized absolute path. Syscall paths already are; the
/// kernel shell/`run` may pass a root-relative name, which gets one `/`
/// prefixed (no `.`/`..` processing: the FAT backend keeps its old rules).
fn abs_path<'a>(path: &'a str, buf: &'a mut [u8; RESOLVED_MAX]) -> Option<&'a str> {
    if path.starts_with('/') {
        return Some(path);
    }
    let src = path.as_bytes();
    if src.len() + 1 > buf.len() {
        return None;
    }
    buf[0] = b'/';
    buf[1..1 + src.len()].copy_from_slice(src);
    core::str::from_utf8(&buf[..1 + src.len()]).ok()
}

/// Split `abs` at its mount: `(fs, backend path, is_mount_point)`. The
/// backend path is the mount-relative absolute path (`"/"` at the mount
/// point); for the root mount it is `abs` itself, so step 4 copies nothing.
fn resolve<'a>(abs: &'a str, out: &'a mut [u8; RESOLVED_MAX]) -> Option<(Fs, &'a str, bool)> {
    let ms = mounts();
    let n = mount_count();
    let mut paths = [""; MAX_MOUNTS];
    for i in 0..n {
        paths[i] = ms[i].expect("vfs: hole in the mount table").path;
    }
    let (idx, rel) = kcore::vfs::find(&paths[..n], abs)?;
    let m = ms[idx].expect("vfs: mount disappeared");
    let is_mount_point = rel.is_empty();
    let backend = if m.path == "/" {
        abs
    } else if is_mount_point {
        "/"
    } else {
        let b = rel.as_bytes();
        if b.len() + 1 > out.len() {
            return None;
        }
        out[0] = b'/';
        out[1..1 + b.len()].copy_from_slice(b);
        core::str::from_utf8(&out[..1 + b.len()]).ok()?
    };
    Some((m.fs, backend, is_mount_point))
}

fn parent_of(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) => "/",
        Some(i) => &path[..i],
        None => "/",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VfsError {
    NotFound,
    IsDir,
    NotReadable,
    NotWritable,
    Seek,
    MountPoint,
    Io,
}

/// `stat`: `(size, is_dir)` with the backend's ENTRY size (the last committed
/// size for FAT, not an open file's live size). A mount point is an empty
/// directory.
pub fn lookup(path: &str) -> Option<(u64, bool)> {
    if mount_at(path).is_some() {
        return Some((0, true));
    }
    let mut ib = [0u8; RESOLVED_MAX];
    let mut ob = [0u8; RESOLVED_MAX];
    let abs = abs_path(path, &mut ib)?;
    let (fs, rel, _) = resolve(abs, &mut ob)?;
    match fs {
        Fs::Fat => fat::stat(rel).map(|(size, is_dir)| (size as u64, is_dir)),
    }
}

/// Directory listing: the backend's entries (`.`, `..` included, as before)
/// plus direct child mount points sorted by name (`0`, directory), shadowed
/// by a same-named backend entry.
pub fn list(path: &str) -> Option<Vec<(String, u32, bool)>> {
    let mut ib = [0u8; RESOLVED_MAX];
    let mut ob = [0u8; RESOLVED_MAX];
    let abs = abs_path(path, &mut ib)?;
    let (fs, rel, _) = resolve(abs, &mut ob)?;
    let mut out = match fs {
        Fs::Fat => fat::list(rel)?,
    };
    let ms = mounts();
    let n = mount_count();
    let mut extra = [""; MAX_MOUNTS];
    let mut ne = 0;
    for m in ms[..n].iter().flatten() {
        if m.path == "/" || parent_of(m.path) != abs {
            continue;
        }
        let name = &m.path[m.path.rfind('/').expect("vfs: mount without /") + 1..];
        if out.iter().any(|(existing, _, _)| existing == name) {
            continue;
        }
        extra[ne] = name;
        ne += 1;
    }
    let mut i = 1;
    while i < ne {
        let mut j = i;
        while j > 0 && extra[j - 1] > extra[j] {
            extra.swap(j - 1, j);
            j -= 1;
        }
        i += 1;
    }
    for name in &extra[..ne] {
        out.push((String::from(*name), 0, true));
    }
    Some(out)
}

#[derive(Clone, Copy)]
pub enum OpenMode {
    Read,
    Write {
        create: bool,
        trunc: bool,
        append: bool,
    },
}

enum FsHandle {
    Fat { id: fat::FileId, cur: fat::Cursor },
}

/// An open VFS file: filesystem tag, backend handle, and the per-descriptor
/// state `fd.rs` used to keep (position, direction, append).
pub struct VfsFile {
    fs: Fs,
    h: FsHandle,
    pos: u64,
    readable: bool,
    writable: bool,
    append: bool,
}

/// Open a file. A mount point is a directory (`IsDir`); everything else is
/// delegated to the mounted backend with the mount-relative path.
pub fn open(path: &str, mode: OpenMode) -> Result<VfsFile, VfsError> {
    let mut ib = [0u8; RESOLVED_MAX];
    let mut ob = [0u8; RESOLVED_MAX];
    let abs = abs_path(path, &mut ib).ok_or(VfsError::NotFound)?;
    let (fs, rel, is_mount_point) = resolve(abs, &mut ob).ok_or(VfsError::NotFound)?;
    if is_mount_point {
        return Err(VfsError::IsDir);
    }
    let (readable, writable, create, trunc, append) = match mode {
        OpenMode::Read => (true, false, false, false, false),
        OpenMode::Write {
            create,
            trunc,
            append,
        } => (false, true, create, trunc, append),
    };
    match fs {
        Fs::Fat => {
            let id = fat::open_file(rel, create, trunc).map_err(|e| {
                if e == fat::ERR_IS_DIR {
                    VfsError::IsDir
                } else {
                    VfsError::Io
                }
            })?;
            Ok(VfsFile {
                fs,
                h: FsHandle::Fat {
                    id,
                    cur: fat::Cursor::new(),
                },
                pos: 0,
                readable,
                writable,
                append,
            })
        }
    }
}

impl VfsFile {
    /// Read at the descriptor position and advance it.
    pub fn read(&mut self, dst: &mut [u8]) -> Result<usize, VfsError> {
        if !self.readable {
            return Err(VfsError::NotReadable);
        }
        let n = self.read_at(self.pos, dst)?;
        self.pos += n as u64;
        Ok(n)
    }

    /// Read at `off` without changing the position (the ELF loader).
    pub fn read_at(&mut self, off: u64, dst: &mut [u8]) -> Result<usize, VfsError> {
        match (self.fs, &mut self.h) {
            (Fs::Fat, FsHandle::Fat { id, cur }) => {
                fat::read_at(*id, cur, off, dst).map_err(|_| VfsError::Io)
            }
        }
    }

    /// Write at the descriptor position (append ignores it), advance it.
    pub fn write(&mut self, src: &[u8]) -> Result<usize, VfsError> {
        if !self.writable {
            return Err(VfsError::NotWritable);
        }
        if self.append {
            self.pos = self.size();
        }
        match (self.fs, &mut self.h) {
            (Fs::Fat, FsHandle::Fat { id, cur }) => {
                fat::write_at(*id, cur, self.pos, src).map_err(|_| VfsError::Io)?;
            }
        }
        self.pos += src.len() as u64;
        Ok(src.len())
    }

    /// Reposition within the live size (unsigned offsets, as before).
    pub fn lseek(&mut self, offset: u64, whence: u64) -> Result<u64, VfsError> {
        let size = self.size();
        let base = match whence {
            SEEK_SET => 0,
            SEEK_CUR => self.pos,
            SEEK_END => size,
            _ => return Err(VfsError::Seek),
        };
        let new = base.checked_add(offset).ok_or(VfsError::Seek)?;
        if new > size {
            return Err(VfsError::Seek);
        }
        self.pos = new;
        Ok(new)
    }

    /// Live size (a FAT open node's current size, not the entry's).
    pub fn size(&self) -> u64 {
        match (self.fs, &self.h) {
            (Fs::Fat, FsHandle::Fat { id, .. }) => fat::size(*id),
        }
    }

    /// Make a writable file's metadata durable; no-op for read-only files.
    pub fn commit(&mut self) -> Result<(), VfsError> {
        if !self.writable {
            return Ok(());
        }
        match (self.fs, &mut self.h) {
            (Fs::Fat, FsHandle::Fat { id, .. }) => fat::commit(*id).map_err(|_| VfsError::Io),
        }
    }

    /// Release the backend handle (exactly once, from `OpenFile::drop`).
    pub fn close(&mut self) -> Result<(), VfsError> {
        match (self.fs, &mut self.h) {
            (Fs::Fat, FsHandle::Fat { id, .. }) => fat::close(*id).map_err(|_| VfsError::Io),
        }
    }
}

enum PathOp {
    Unlink,
    Mkdir,
    Rmdir,
}

fn path_op(path: &str, op: PathOp) -> Result<(), VfsError> {
    if mount_at(path).is_some() {
        return Err(VfsError::MountPoint);
    }
    let mut ib = [0u8; RESOLVED_MAX];
    let mut ob = [0u8; RESOLVED_MAX];
    let abs = abs_path(path, &mut ib).ok_or(VfsError::NotFound)?;
    let (fs, rel, _) = resolve(abs, &mut ob).ok_or(VfsError::NotFound)?;
    match fs {
        Fs::Fat => match op {
            PathOp::Unlink => fat::unlink(rel),
            PathOp::Mkdir => fat::mkdir(rel),
            PathOp::Rmdir => fat::rmdir(rel),
        }
        .map_err(|_| VfsError::Io),
    }
}

pub fn unlink(path: &str) -> Result<(), VfsError> {
    path_op(path, PathOp::Unlink)
}

pub fn mkdir(path: &str) -> Result<(), VfsError> {
    path_op(path, PathOp::Mkdir)
}

pub fn rmdir(path: &str) -> Result<(), VfsError> {
    path_op(path, PathOp::Rmdir)
}
