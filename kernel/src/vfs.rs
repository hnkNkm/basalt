//! Virtual filesystem: the mount table and backend dispatch.
//!
//! One console, one namespace. `vfs::init` mounts the FAT volume at `/` when
//! the disk carries one and ALWAYS mounts devfs at `/dev`, tmpfs at `/tmp` and
//! procfs at `/proc` (they need no disk). A mount path is a normalized
//! absolute `&'static str`; lookups take the LONGEST matching mount
//! (`kcore::vfs::find`, boundary at `/`, case-sensitive: `/TMP` is NOT the
//! tmpfs) and pass the backend a mount-relative absolute path (`"/"` at the
//! mount point, otherwise `"/name"`). Syscalls hand in normalized absolute
//! paths; the kernel shell and `run` may hand in root-relative names, which
//! are prefixed with one `/` without lexical processing (so FAT keeps refusing
//! `..` exactly as before).
//!
//! Everything here runs under the BKL in syscall/termination context. The
//! per-open backend handle lives in `VfsFile`; the descriptor position,
//! direction and append flag are VFS policy. `fd.rs` knows no filesystem:
//! `FileKind::File` holds a `VfsFile` and the last-reference drop calls
//! `VfsFile::commit` then `VfsFile::close` (invariants 11/12 keep their
//! per-backend ordering). Mount points are directories: `lookup` reports
//! `(0, true)`, `open` is `IsDir`, `list` lists the backend root plus direct
//! child mounts (sorted, shadowing a same-named backend entry), and
//! `unlink`/`mkdir`/`rmdir` on a mount point fail before reaching a backend.
//! A directory that exists only as the parent of mounts (e.g. `/` without a
//! FAT volume) is synthesized as an empty directory.
//!
//! Step 4's `ls` output is unchanged; step 5 adds the three mount directories
//! after the FAT entries. No VFS operation allocates per I/O; per-open
//! allocation is limited to what the backend needs (a `Dir` snapshot, a
//! procfs snapshot buffer, a FAT node).

use crate::{devfs, fat, procfs, tmpfs};
use alloc::string::String;
use alloc::vec::Vec;
use common::{O_RDONLY, O_RDWR, O_WRONLY, SEEK_CUR, SEEK_END, SEEK_SET};
use kcore::path::RESOLVED_MAX;

/// Most simultaneous mounts (root + dev/tmp/proc + slack).
pub const MAX_MOUNTS: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fs {
    Fat,
    Dev,
    Tmp,
    Proc,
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

/// Mount the disk filesystem (when present) and the always-available
/// pseudo-filesystems. The only boot-time FAT caller besides the FAT module.
pub fn init() {
    fat::init();
    if fat::mounted() {
        mount("/", Fs::Fat);
    }
    tmpfs::init();
    mount("/dev", Fs::Dev);
    mount("/tmp", Fs::Tmp);
    mount("/proc", Fs::Proc);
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

/// `path` as an absolute path with runs of `/` collapsed and no trailing `/`
/// (except the root itself). Syscall paths are already normalized by
/// `kcore::path::resolve`; the kernel shell/`run` may pass a root-relative
/// name, which gets a leading `/`. `.`/`..` are NOT resolved here: the
/// backends keep their old rules (FAT refuses them), so a kernel-shell path
/// can never escape a mount lexically.
fn abs_path<'a>(path: &'a str, buf: &'a mut [u8; RESOLVED_MAX]) -> Option<&'a str> {
    let src = if path.starts_with('/') {
        path
    } else {
        if path.len() + 1 > buf.len() {
            return None;
        }
        let mut n = 1;
        buf[0] = b'/';
        for &b in path.as_bytes() {
            if b == b'/' && buf[n - 1] == b'/' {
                continue;
            }
            if n == buf.len() {
                return None;
            }
            buf[n] = b;
            n += 1;
        }
        while n > 1 && buf[n - 1] == b'/' {
            n -= 1;
        }
        return core::str::from_utf8(&buf[..n]).ok();
    };
    let mut n = 0;
    for &b in src.as_bytes() {
        if b == b'/' && n > 0 && buf[n - 1] == b'/' {
            continue;
        }
        if n == buf.len() {
            return None;
        }
        buf[n] = b;
        n += 1;
    }
    while n > 1 && buf[n - 1] == b'/' {
        n -= 1;
    }
    if n == 0 {
        buf[0] = b'/';
        n = 1;
    }
    core::str::from_utf8(&buf[..n]).ok()
}

fn parent_of(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) => "/",
        Some(i) => &path[..i],
        None => "/",
    }
}

/// A path with no backend of its own but at least one mount below it (today
/// only `/` when the FAT volume is missing: dev/tmp/proc still exist).
fn virtual_dir(path: &str) -> bool {
    let ms = mounts();
    ms.iter()
        .flatten()
        .any(|m| m.path != path && parent_of(m.path) == path)
}

/// Split `abs` at its mount: `(fs, backend path, is_mount_point)`. The backend
/// path is the mount-relative absolute path (`"/"` at the mount point); for
/// the root mount it is `abs` itself.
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

/// The name below a mount or directory: `"/null"` -> `"null"`, `"/"` -> `""`.
fn leaf(backend: &str) -> &str {
    backend.strip_prefix('/').unwrap_or(backend)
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
/// directory; a synthesized mount parent is an empty directory.
pub fn lookup(path: &str) -> Option<(u64, bool)> {
    statx(path).map(|(size, is_dir, _)| (size, is_dir))
}

/// `statx`: `(size, is_dir, mtime)` with the backend's ENTRY size and modify
/// time in UTC Unix seconds (0 when the backend has no timestamp). Mount
/// points and synthesized mount parents are empty directories with mtime 0.
pub fn statx(path: &str) -> Option<(u64, bool, u64)> {
    if mount_at(path).is_some() {
        return Some((0, true, 0));
    }
    let mut ib = [0u8; RESOLVED_MAX];
    let mut ob = [0u8; RESOLVED_MAX];
    let abs = abs_path(path, &mut ib)?;
    let Some((fs, rel, _)) = resolve(abs, &mut ob) else {
        return virtual_dir(abs).then_some((0, true, 0));
    };
    match fs {
        Fs::Fat => fat::statx(rel).map(|(size, is_dir, mtime)| (size as u64, is_dir, mtime)),
        Fs::Dev => devfs::lookup(leaf(rel)).map(|_| (0, false, 0)),
        Fs::Tmp => tmpfs::statx(rel),
        Fs::Proc => procfs::lookup(leaf(rel)).map(|(size, is_dir)| (size, is_dir, 0)),
    }
}

/// Set a regular file's modify time (UTC Unix seconds). FAT and tmpfs files
/// are supported; directories, mount points, devfs/procfs and missing paths
/// fail.
pub fn utime(path: &str, unix_secs: u64) -> Result<(), VfsError> {
    if mount_at(path).is_some() {
        return Err(VfsError::MountPoint);
    }
    let mut ib = [0u8; RESOLVED_MAX];
    let mut ob = [0u8; RESOLVED_MAX];
    let abs = abs_path(path, &mut ib).ok_or(VfsError::NotFound)?;
    let (fs, rel, _) = resolve(abs, &mut ob).ok_or(VfsError::NotFound)?;
    match fs {
        Fs::Fat => fat::utime(rel, unix_secs).map_err(|_| VfsError::Io),
        Fs::Tmp => tmpfs::utime(rel, unix_secs),
        Fs::Dev | Fs::Proc => Err(VfsError::Io),
    }
}

/// Change the size of a regular file (`SYS_TRUNCATE`). FAT and tmpfs files
/// are supported; mount points, directories, devfs/procfs and missing paths
/// fail.
pub fn truncate(path: &str, len: u64) -> Result<(), VfsError> {
    if mount_at(path).is_some() {
        return Err(VfsError::MountPoint);
    }
    let mut ib = [0u8; RESOLVED_MAX];
    let mut ob = [0u8; RESOLVED_MAX];
    let abs = abs_path(path, &mut ib).ok_or(VfsError::NotFound)?;
    let (fs, rel, _) = resolve(abs, &mut ob).ok_or(VfsError::NotFound)?;
    match fs {
        Fs::Fat => fat::truncate(rel, len).map_err(|_| VfsError::Io),
        Fs::Tmp => tmpfs::truncate(rel, len),
        Fs::Dev | Fs::Proc => Err(VfsError::Io),
    }
}

/// Root-FAT capacity `(total_bytes, free_bytes, used_bytes)`, or None when
/// no FAT filesystem is mounted at `/`.
pub fn fs_info() -> Option<(u64, u64, u64)> {
    if !matches!(mount_at("/"), Some(Fs::Fat)) {
        return None;
    }
    fat::fs_info()
}

/// Directory listing: the backend's entries plus direct child mount points
/// sorted by name (`0`, directory). A direct child mount HIDES a backend entry
/// with the exact same name (case-sensitive, matching resolution: a FAT `TMP`
/// and the `tmp` mount coexist, while a backend entry literally named `tmp`
/// is hidden). FAT/tmpfs keep their `.`/`..` convention; `fd` filters them for
/// `getdents`.
pub fn list(path: &str) -> Option<Vec<(String, u32, bool)>> {
    let mut ib = [0u8; RESOLVED_MAX];
    let mut ob = [0u8; RESOLVED_MAX];
    let abs = abs_path(path, &mut ib)?;
    let mut out = match resolve(abs, &mut ob) {
        Some((Fs::Fat, rel, _)) => fat::list(rel)?,
        // devfs/procfs have a single fixed directory: a deeper path is not
        // one (the fd layer falls back to `list` on a failed read-open, so a
        // permissive backend here would turn `/dev/nosuch` into a directory).
        Some((Fs::Dev, "/", _)) => devfs::list(),
        Some((Fs::Tmp, rel, _)) => tmpfs::list(rel)?,
        Some((Fs::Proc, "/", _)) => procfs::list(),
        Some(_) => return None,
        None if virtual_dir(abs) => Vec::new(),
        None => return None,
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
        // Resolution is case-sensitive, so only an exact-name entry loses:
        // the mount is the directory the path resolves to. FAT's case-folded
        // names are compared as listed (a `TMP` entry does not hide `tmp`).
        if let Some(pos) = out.iter().position(|(existing, _, _)| existing == name) {
            out.remove(pos);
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
        excl: bool,
    },
    /// Both directions on one descriptor (`O_RDWR`): the same create/trunc/
    /// append/excl policy as `Write`, plus a readable handle.
    ReadWrite {
        create: bool,
        trunc: bool,
        append: bool,
        excl: bool,
    },
}

enum FsHandle {
    Fat { id: fat::FileId, cur: fat::Cursor },
    Dev(devfs::DevId),
    Tmp(tmpfs::Handle),
    Proc(procfs::Snapshot),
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

/// Open a file. A mount point or a synthesized mount parent is a directory
/// (`IsDir`). Devices accept and ignore `O_CREAT`/`O_TRUNC`/`O_APPEND` but
/// reject `O_EXCL`; procfs is read-only (a write open is `NotWritable`) and
/// also rejects `O_EXCL`. FAT/tmpfs perform the `O_EXCL` check and creation
/// atomically under the BKL.
pub fn open(path: &str, mode: OpenMode) -> Result<VfsFile, VfsError> {
    let mut ib = [0u8; RESOLVED_MAX];
    let mut ob = [0u8; RESOLVED_MAX];
    let abs = abs_path(path, &mut ib).ok_or(VfsError::NotFound)?;
    let Some((fs, rel, is_mount_point)) = resolve(abs, &mut ob) else {
        return if virtual_dir(abs) {
            Err(VfsError::IsDir)
        } else {
            Err(VfsError::NotFound)
        };
    };
    if is_mount_point {
        return Err(VfsError::IsDir);
    }
    let (readable, writable, create, trunc, append, excl) = match mode {
        OpenMode::Read => (true, false, false, false, false, false),
        OpenMode::Write {
            create,
            trunc,
            append,
            excl,
        } => (false, true, create, trunc, append, excl),
        OpenMode::ReadWrite {
            create,
            trunc,
            append,
            excl,
        } => (true, true, create, trunc, append, excl),
    };
    let h = match fs {
        Fs::Fat => {
            let id = fat::open_file(rel, create, trunc, excl).map_err(|e| {
                if e == fat::ERR_IS_DIR {
                    VfsError::IsDir
                } else {
                    VfsError::Io
                }
            })?;
            FsHandle::Fat {
                id,
                cur: fat::Cursor::new(),
            }
        }
        Fs::Dev => {
            if excl {
                return Err(VfsError::Io);
            }
            let id = devfs::lookup(leaf(rel)).ok_or(VfsError::NotFound)?;
            if id == devfs::DevId::Tty && !crate::process::has_ctty() {
                return Err(VfsError::NotFound);
            }
            FsHandle::Dev(id)
        }
        Fs::Tmp => FsHandle::Tmp(tmpfs::open(rel, create, trunc, excl)?),
        Fs::Proc => {
            if writable || excl {
                return Err(VfsError::NotWritable);
            }
            FsHandle::Proc(procfs::open(leaf(rel))?)
        }
    };
    Ok(VfsFile {
        fs,
        h,
        pos: 0,
        readable,
        writable,
        append,
    })
}

impl VfsFile {
    /// Whether this descriptor was opened for reading (regular files, procfs,
    /// devices and `/dev/tty` read handles; poll readiness).
    pub fn is_readable(&self) -> bool {
        self.readable
    }

    /// Whether this descriptor was opened for writing (regular files and
    /// writable devices; poll readiness).
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// `F_GETFL` access mode: `O_RDONLY`, `O_WRONLY` or `O_RDWR` according
    /// to the open direction.
    pub fn access_mode(&self) -> u64 {
        match (self.readable, self.writable) {
            (true, true) => O_RDWR,
            (false, true) => O_WRONLY,
            _ => O_RDONLY,
        }
    }

    /// Whether writes append at the live end (`F_GETFL` `O_APPEND`).
    pub fn append(&self) -> bool {
        self.append
    }

    /// Toggle append mode (`F_SETFL` `O_APPEND`). Applies to regular files;
    /// devices accept and ignore it.
    pub fn set_append(&mut self, on: bool) {
        self.append = on;
    }

    /// True for a readable `/dev/tty` handle: the console input behind the
    /// same foreground gate as fd 0 (the fd layer checks readiness/wakes).
    pub fn console_input(&self) -> bool {
        self.readable && self.fs == Fs::Dev && matches!(self.h, FsHandle::Dev(devfs::DevId::Tty))
    }

    /// True for a writable `/dev/tty` handle: console output, subject to the
    /// same 1 MiB per-call cap as stdout/stderr.
    pub fn console_output(&self) -> bool {
        self.writable && self.fs == Fs::Dev && matches!(self.h, FsHandle::Dev(devfs::DevId::Tty))
    }

    /// Read at the descriptor position and advance it (devices have no
    /// position; `/dev/tty` was made ready by the fd layer).
    pub fn read(&mut self, dst: &mut [u8]) -> Result<usize, VfsError> {
        if !self.readable {
            return Err(VfsError::NotReadable);
        }
        match (self.fs, &mut self.h) {
            (Fs::Fat, FsHandle::Fat { id, cur }) => {
                let n = fat::read_at(*id, cur, self.pos, dst).map_err(|_| VfsError::Io)?;
                self.pos += n as u64;
                Ok(n)
            }
            (Fs::Dev, FsHandle::Dev(id)) => devfs::read(*id, dst).map_err(|_| VfsError::Io),
            (Fs::Tmp, FsHandle::Tmp(h)) => {
                let n = tmpfs::read(h, self.pos, dst)?;
                self.pos += n as u64;
                Ok(n)
            }
            (Fs::Proc, FsHandle::Proc(s)) => {
                let n = s.read(self.pos, dst);
                self.pos += n as u64;
                Ok(n)
            }
            _ => Err(VfsError::Io),
        }
    }

    /// Read at `off` without changing the position (the ELF loader).
    pub fn read_at(&mut self, off: u64, dst: &mut [u8]) -> Result<usize, VfsError> {
        match (self.fs, &mut self.h) {
            (Fs::Fat, FsHandle::Fat { id, cur }) => {
                fat::read_at(*id, cur, off, dst).map_err(|_| VfsError::Io)
            }
            (Fs::Tmp, FsHandle::Tmp(h)) => tmpfs::read(h, off, dst),
            (Fs::Proc, FsHandle::Proc(s)) => Ok(s.read(off, dst)),
            _ => Err(VfsError::Io),
        }
    }

    /// Write at the descriptor position (append ignores it), advance it by the
    /// bytes written. tmpfs may return a partial count; no bytes fit -> error.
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
                self.pos += src.len() as u64;
                Ok(src.len())
            }
            (Fs::Dev, FsHandle::Dev(id)) => devfs::write(*id, src).map_err(|_| VfsError::Io),
            (Fs::Tmp, FsHandle::Tmp(h)) => {
                let n = tmpfs::write(h, self.pos, src)?;
                self.pos += n as u64;
                Ok(n)
            }
            _ => Err(VfsError::NotWritable),
        }
    }

    /// Reposition within the live size. Devices are not seekable.
    pub fn lseek(&mut self, offset: u64, whence: u64) -> Result<u64, VfsError> {
        if self.fs == Fs::Dev {
            return Err(VfsError::Seek);
        }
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

    /// Live size (a FAT open node's current size, the tmpfs size, a procfs
    /// snapshot's length); devices are 0.
    pub fn size(&self) -> u64 {
        match (self.fs, &self.h) {
            (Fs::Fat, FsHandle::Fat { id, .. }) => fat::size(*id),
            (Fs::Dev, _) => 0,
            (Fs::Tmp, FsHandle::Tmp(h)) => tmpfs::size(h),
            (Fs::Proc, FsHandle::Proc(s)) => s.size(),
            _ => 0,
        }
    }

    /// Metadata for `SYS_FSTATX`: `(size, is_dir, mtime)`. FAT reports the
    /// directory entry's committed size and modify time (matching
    /// `vfs::statx(path)`; an unlinked open file reports its live size and
    /// mtime 0), tmpfs the live inode, procfs the open snapshot's length,
    /// and devfs size 0/mtime 0. `None` when the backend cannot report it.
    pub fn statx(&self) -> Option<(u64, bool, u64)> {
        match (self.fs, &self.h) {
            (Fs::Fat, FsHandle::Fat { id, .. }) => fat::statx_id(*id),
            (Fs::Dev, _) => Some((0, false, 0)),
            (Fs::Tmp, FsHandle::Tmp(h)) => tmpfs::statx_handle(h),
            (Fs::Proc, FsHandle::Proc(s)) => Some((s.size(), false, 0)),
            _ => None,
        }
    }

    /// `SYS_FTRUNCATE`: change the size of a writable regular FAT/tmpfs
    /// file. The change is committed immediately (FAT entry/FAT/FLUSH), so
    /// metadata syscalls observe it before close.
    pub fn truncate(&mut self, len: u64) -> Result<(), VfsError> {
        if !self.writable {
            return Err(VfsError::NotWritable);
        }
        match (self.fs, &mut self.h) {
            (Fs::Fat, FsHandle::Fat { id, .. }) => {
                fat::truncate_id(*id, len).map_err(|_| VfsError::Io)?;
                fat::commit(*id).map_err(|_| VfsError::Io)
            }
            (Fs::Tmp, FsHandle::Tmp(h)) => tmpfs::truncate_handle(h, len),
            _ => Err(VfsError::Io),
        }
    }

    /// `SYS_FSYNC`: flush this descriptor's filesystem state. FAT commits
    /// the open node and flushes FAT copies/FSInfo plus AHCI FLUSH CACHE;
    /// tmpfs/procfs/devfs and non-file descriptors have nothing persistent
    /// to sync and succeed.
    pub fn fsync(&mut self) -> Result<(), VfsError> {
        match (self.fs, &mut self.h) {
            (Fs::Fat, FsHandle::Fat { id, .. }) => fat::fsync(*id).map_err(|_| VfsError::Io),
            _ => Ok(()),
        }
    }

    /// Make a writable file's metadata durable; no-op for the memory
    /// filesystems and devices.
    pub fn commit(&mut self) -> Result<(), VfsError> {
        if !self.writable {
            return Ok(());
        }
        match (self.fs, &mut self.h) {
            (Fs::Fat, FsHandle::Fat { id, .. }) => fat::commit(*id).map_err(|_| VfsError::Io),
            _ => Ok(()),
        }
    }

    /// Release the backend handle (exactly once, from `OpenFile::drop`).
    /// tmpfs frees the pages/inode of an unlinked file on its last close.
    pub fn close(&mut self) -> Result<(), VfsError> {
        match (self.fs, &mut self.h) {
            (Fs::Fat, FsHandle::Fat { id, .. }) => fat::close(*id).map_err(|_| VfsError::Io),
            (Fs::Tmp, FsHandle::Tmp(h)) => tmpfs::close(h),
            _ => Ok(()),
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
    match (fs, op) {
        (Fs::Fat, PathOp::Unlink) => fat::unlink(rel).map_err(|_| VfsError::Io),
        (Fs::Fat, PathOp::Mkdir) => fat::mkdir(rel).map_err(|_| VfsError::Io),
        (Fs::Fat, PathOp::Rmdir) => fat::rmdir(rel).map_err(|_| VfsError::Io),
        (Fs::Tmp, PathOp::Unlink) => tmpfs::unlink(rel),
        (Fs::Tmp, PathOp::Mkdir) => tmpfs::mkdir(rel),
        (Fs::Tmp, PathOp::Rmdir) => tmpfs::rmdir(rel),
        // devfs/procfs entries are fixed: no creation or removal.
        _ => Err(VfsError::Io),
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

/// Rename a file or directory inside one FAT mount (or a file within tmpfs).
/// The two paths must resolve to the SAME backend (no mount crossing or
/// pseudo-filesystem); the FAT layer implements same-directory and
/// cross-directory moves of files and directories (rewriting the moved
/// directory's `..` entry) and enforces the `replace` flag; tmpfs still
/// renames files only. Mount points never rename.
pub fn rename(src: &str, dst: &str, replace: bool) -> Result<(), VfsError> {
    if mount_at(src).is_some() || mount_at(dst).is_some() {
        return Err(VfsError::MountPoint);
    }
    let mut ib = [0u8; RESOLVED_MAX];
    let mut ob = [0u8; RESOLVED_MAX];
    let abs_src = abs_path(src, &mut ib).ok_or(VfsError::NotFound)?;
    let abs_dst = abs_path(dst, &mut ob).ok_or(VfsError::NotFound)?;
    let mut sb = [0u8; RESOLVED_MAX];
    let mut db = [0u8; RESOLVED_MAX];
    let Some((sfs, srel, false)) = resolve(abs_src, &mut sb) else {
        return Err(VfsError::NotFound);
    };
    let Some((dfs, drel, false)) = resolve(abs_dst, &mut db) else {
        return Err(VfsError::NotFound);
    };
    match (sfs, dfs) {
        (Fs::Fat, Fs::Fat) => fat::rename(srel, drel, replace).map_err(|_| VfsError::Io),
        (Fs::Tmp, Fs::Tmp) => tmpfs::rename(srel, drel, replace),
        // Mount/pseudo-filesystem crossings are not renames.
        _ => Err(VfsError::Io),
    }
}

/// Flush the FAT cache and every dirty open FAT node, then the AHCI cache.
/// Other backends have no delayed write metadata.
pub fn sync() -> Result<(), VfsError> {
    fat::sync().map_err(|_| VfsError::Io)
}
