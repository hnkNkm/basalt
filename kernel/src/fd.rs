//! Per-process file descriptor table over shared open-file objects.
//!
//! An fd slot is a counted reference (`Rc<OpenFile>`) to an open-file
//! description, so `dup`, `dup2` and `spawn` (which hands fds 0/1/2 to the
//! child) share the SAME object: position, pipe ends and write buffers are
//! shared exactly like POSIX descriptors. `FdTable` only manages slots; all
//! I/O goes through `OpenFile` (interior `RefCell`), so a syscall clones the
//! `Rc` out of the table and works on it with no table or scheduler borrow
//! live.
//!
//! SAFETY of `Rc`/`RefCell` here: all kernel work holds the BKL (one CPU at a time) and every
//! access to a process's fd table happens with IF=0 (interrupt and syscall
//! gates) from code that holds no other reference into it: a syscall, or
//! process termination (`process::terminate_current`, which drops the whole
//! table). Termination is reached from a syscall (`exit`), a ring-3 fault, or
//! the end of an interrupt handler that interrupted RING 3
//! (`deliver_signals`): the interrupted code was user code, so no kernel
//! code with a live borrow of any fd table or open file was running, and the
//! IRQ's EOI is already sent. The IRQ handlers themselves never touch fds.
//! The non-atomic counts and the `RefCell` flags can therefore never be
//! observed concurrently. The tables live inside `process::Sched`, whose cell
//! is `unsafe impl Sync` on exactly that premise.
//!
//! Standard descriptors 0/1/2 are installed by `process::run` (fresh objects)
//! or inherited from the parent by `spawn`; fds 3 and above are NOT
//! inherited (an implicit close-on-spawn), which keeps pipe ends and a shell's
//! saved descriptors out of children so EOF works. A descriptor may carry the
//! POSIX `FD_CLOEXEC` flag, which belongs to the SLOT (not the shared open
//! file): `dup`/`dup2` give the new slot a clear flag, `fork` copies it, and
//! a successful `exec` closes every flagged slot AFTER the new image is
//! committed (see `process::close_on_exec`); a failed exec touches nothing.
//! `spawn` is fork+exec-like: a flagged slot among 0/1/2 is not installed in
//! the child either (the child gets it empty). `open`/`pipe`/`socket` take the
//! flag at creation, `fcntl` reads and changes it. `read(0)` never waits here:
//! when no complete line is queued (`keyboard::input_ready`) it consumes
//! nothing and reports `Io::Block(Wait::Stdin)`, and the syscall layer blocks
//! the process and restarts the syscall after the next keyboard IRQ. Regular
//! file descriptors (`FileKind::File`) hold a VFS handle (`vfs::VfsFile`):
//! nothing of the file is held in the kernel heap, `read`/`write` go through
//! the mounted filesystem at the descriptor's position (shared by `dup`s,
//! private to separate `open`s) and a backend chain cache. Directory
//! descriptors are snapshots of `vfs::list` (without `.`/`..`) as
//! ready-to-copy `DirEnt` records.
//!
//! `open` with `O_WRONLY` (or `O_RDWR`) creates a missing file (`O_CREAT`),
//! empties an existing one (`O_TRUNC`, the old data stays on disk until the
//! commit) and otherwise writes in place; `O_APPEND` moves `pos` to the live
//! end before every write. `O_EXCL` (32, valid only with `O_CREAT` in the
//! writable modes) fails with -1 when the name already exists, without
//! truncating or changing it; FAT and tmpfs check and create in one
//! BKL-atomic operation, while devfs and procfs reject it. Data is written
//! through to disk as it is written; the file's
//! metadata is made durable by `vfs::VfsFile::commit` (the backend's drop
//! hook), which runs when the LAST reference to the object goes away: at
//! `close`, at an overwriting `dup2`, or when the process's table is dropped
//! as the process terminates (exit, kill, fault: in `terminate_current`,
//! before it switches away, not at reap), and ends with `VfsFile::close`.
//! Those FAT I/O calls poll AHCI with IF=0, so for their duration PIT ticks
//! are lost (a large file costs uptime, nothing else). Several descriptors
//! opened on the same file share one live size and chain inside the backend
//! (a reader sees what any writer has written so far; `stat` shows the size
//! of the last commit);
//! a file unlinked while open stays readable and writable until the last
//! close, then its clusters are freed. `lseek` accepts offsets up to the LIVE
//! size. A descriptor is read-only (`O_RDONLY`), write-only (`O_WRONLY`) or
//! read-write (`O_RDWR`); a read-write descriptor holds ONE shared position
//! (this OS does not keep separate read/write offsets), and devices stay
//! non-seekable.
//!
//! Pipes (`FileKind::PipeRead`/`PipeWrite`) share one 4 KiB ring (`Pipe`) with
//! reader and writer counts of live end objects. A read on an empty pipe
//! blocks while writers exist (`Wait::PipeRead`, restart), then returns 0; a
//! write stores as much as fits and returns the partial count, blocks only
//! when nothing fits and readers exist (`Wait::PipeWrite`, restart), and fails
//! with -1 when no reader is left. Dropping an end updates the count and wakes
//! the other side (`process::wake_pipe`).
//!
//! Drop context: the last reference to an `OpenFile` is dropped in syscall
//! context (`close`, `dup2`; `read`/`write` temporaries are never the last),
//! in `spawn`'s failure path (never last: the parent still holds the
//! objects), and when a process terminates (`process::terminate_current`:
//! exit, kill, fault; from a syscall, a ring-3 fault, or the tail of an IRQ
//! that interrupted ring 3, see the SAFETY note above). The `destroy_slot`
//! drop at reap is only a fallback on an already empty table. IRQ1/IRQ0
//! themselves only flip scheduler state (`wake_*`, `mark_kill`). The drop
//! calls `process::wake_pipe`, so the table is moved out of its slot first and
//! no scheduler borrow is live.
//!
//! Errors are `&'static str`; the syscall layer maps them to `u64::MAX` (-1).

use crate::process::Wait;
use alloc::rc::Rc;
use alloc::vec::Vec;
use common::{
    DirEnt, DIRENT_NAME_MAX, ECHO, FD_CLOEXEC, ISIG, KIND_DIR, KIND_FILE, MAX_FDS, O_APPEND,
    O_RDONLY, O_RDWR, O_WRONLY, POLLERR, POLLHUP, POLLIN, POLLOUT, STDERR_FILENO, STDIN_FILENO,
    STDOUT_FILENO, VEOF, VMIN, VTIME,
};
use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicU64, Ordering};

/// First descriptor handed out by `open_file` (0/1/2 are the std fds).
const FIRST_FILE_FD: usize = STDERR_FILENO as usize + 1;

/// Pipe ring size.
const PIPE_CAP: usize = 4096;

/// Source of pipe ids (they only name what a blocked process waits on).
static NEXT_PIPE_ID: AtomicU64 = AtomicU64::new(1);

/// Result of a transfer that may have to wait: `Done(n)` bytes transferred
/// (0 = EOF for reads), or the reason to block; nothing was consumed then,
/// so the syscall is simply restarted after the wake-up.
pub enum Io {
    Done(usize),
    Block(Wait),
}

/// A pipe: one ring plus the number of live read and write end objects.
pub struct Pipe {
    id: u64,
    buf: Vec<u8>,
    head: usize,
    len: usize,
    readers: u32,
    writers: u32,
}

pub enum FileKind {
    Stdin,
    Stdout,
    Stderr,
    /// A regular file on a mounted filesystem; the VFS handle owns the
    /// backend state and the byte position of the next transfer.
    File {
        file: crate::vfs::VfsFile,
    },
    /// Directory snapshot; `pos` is the next entry `getdents` returns.
    Dir {
        entries: Vec<DirEnt>,
        pos: usize,
    },
    PipeRead(Rc<RefCell<Pipe>>),
    PipeWrite(Rc<RefCell<Pipe>>),
    /// UDP socket: index into the kernel socket table (`net`). The socket
    /// closes with the last reference.
    Udp {
        sock: usize,
    },
    /// TCP connection endpoint: index into the kernel TCP connection table.
    TcpConn(u8),
    /// TCP listening endpoint: index into the kernel TCP listener table.
    TcpListener(u8),
    /// Master side of a pseudo-terminal pair (full-duplex bytes).
    PtyMaster(u8),
    /// Slave side of a pseudo-terminal pair; reads/writes go through that
    /// pair's tty state.
    PtySlave(u8),
}

/// One open-file description (shared by every fd referring to it).
pub struct OpenFile {
    kind: RefCell<FileKind>,
    /// `O_APPEND` for descriptors that are not regular files (regular files
    /// keep the flag in `VfsFile`, where `write` consults it).
    append: Cell<bool>,
}

/// A counted reference to an open file, as stored in fd slots.
pub type FileRef = Rc<OpenFile>;

fn new_ref(kind: FileKind) -> FileRef {
    Rc::new(OpenFile {
        kind: RefCell::new(kind),
        append: Cell::new(false),
    })
}

/// Fresh stdin/stdout/stderr objects (kernel `run`).
pub fn fresh_std() -> [Option<FileRef>; 3] {
    [
        Some(new_ref(FileKind::Stdin)),
        Some(new_ref(FileKind::Stdout)),
        Some(new_ref(FileKind::Stderr)),
    ]
}

/// A new pipe: (read end, write end), each with one live end object.
pub fn new_pipe() -> Result<(FileRef, FileRef), &'static str> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(PIPE_CAP)
        .map_err(|_| "fd: out of memory")?;
    buf.resize(PIPE_CAP, 0);
    let pipe = Rc::new(RefCell::new(Pipe {
        id: NEXT_PIPE_ID.fetch_add(1, Ordering::Relaxed),
        buf,
        head: 0,
        len: 0,
        readers: 1,
        writers: 1,
    }));
    Ok((
        new_ref(FileKind::PipeRead(pipe.clone())),
        new_ref(FileKind::PipeWrite(pipe)),
    ))
}

/// A new open file for UDP socket slot `sock`.
pub fn new_udp(sock: usize) -> FileRef {
    new_ref(FileKind::Udp { sock })
}

/// A new open file for TCP connection slot `conn`.
pub fn new_tcp_conn(conn: u8) -> FileRef {
    new_ref(FileKind::TcpConn(conn))
}

/// A new open file for pair `idx`'s pty master end.
pub fn new_pty_master(idx: u8) -> FileRef {
    new_ref(FileKind::PtyMaster(idx))
}

/// A new open file for pair `idx`'s pty slave end.
pub fn new_pty_slave(idx: u8) -> FileRef {
    new_ref(FileKind::PtySlave(idx))
}

/// Give up one reference to an open file; if it was the last, run the
/// teardown work (flush a writable file, close a pipe end) and report a flush
/// error. Syscall/teardown context only.
pub fn release(f: FileRef) -> Result<(), &'static str> {
    if Rc::strong_count(&f) == 1 {
        let r = f.flush();
        drop(f);
        r
    } else {
        drop(f);
        Ok(())
    }
}

/// The mutable descriptor slots behind an `FdTable` handle. Threads of one
/// process share one core (`Rc` clone), so `open`/`close`/`dup` in one thread
/// are visible in every sibling and the core's `OpenFile` references are
/// dropped only when the last thread's handle goes away.
struct FdCore {
    slots: [Option<FileRef>; MAX_FDS],
    /// `FD_CLOEXEC` per descriptor SLOT (POSIX: the flag belongs to the
    /// descriptor, not to the shared open-file object), one bit each.
    /// Meaningful only while the slot is occupied; every install path sets it.
    cloexec: u64,
}

impl FdCore {
    const fn new() -> Self {
        FdCore {
            slots: [const { None }; MAX_FDS],
            cloexec: 0,
        }
    }
}

/// A process/thread's handle to its descriptor table. `None` is an empty
/// table (free slots and `FdTable::new()`); live processes allocate a core on
/// first install and threads `share` it by cloning the `Rc`. All access holds
/// the BKL (one CPU at a time), so the non-atomic `Rc`/`RefCell` are safe
/// under the same premise as `OpenFile`'s `Rc` (see the module notes).
pub struct FdTable {
    core: Option<Rc<RefCell<FdCore>>>,
}

impl FdTable {
    /// Empty table; usable in the `Process` static initializer. Dropping a
    /// table drops its references (and so does the last-reference work).
    pub const fn new() -> Self {
        FdTable { core: None }
    }

    fn ensure_core(&mut self) -> Rc<RefCell<FdCore>> {
        if self.core.is_none() {
            self.core = Some(Rc::new(RefCell::new(FdCore::new())));
        }
        self.core.as_ref().expect("fd: core").clone()
    }

    /// A new handle for the SAME descriptor table (`clone`): the new thread
    /// shares every slot and flag with the caller.
    pub fn share(&self) -> FdTable {
        match &self.core {
            Some(c) => FdTable {
                core: Some(c.clone()),
            },
            None => FdTable::new(),
        }
    }

    /// Install the standard descriptors (inherited or fresh). Existing
    /// entries are replaced. Every installed (or emptied) slot starts with a
    /// clear flag: `spawn` passes `None` for an inherited flagged slot.
    pub fn install_std(&mut self, std: [Option<FileRef>; 3]) {
        let core = self.ensure_core();
        let mut c = core.borrow_mut();
        for (i, f) in std.into_iter().enumerate() {
            c.slots[i] = f;
            c.cloexec &= !(1u64 << i);
        }
    }

    /// References to fds 0/1/2 for a child (`spawn`). A flagged slot is NOT
    /// handed over (`None`): the child gets it empty, exactly as if the
    /// inherited descriptor had been closed by an exec.
    pub fn clone_std(&self) -> [Option<FileRef>; 3] {
        let Some(core) = &self.core else {
            return [None, None, None];
        };
        let c = core.borrow();
        [
            STDIN_FILENO as usize,
            STDOUT_FILENO as usize,
            STDERR_FILENO as usize,
        ]
        .map(|i| {
            if c.cloexec & (1 << i) != 0 {
                None
            } else {
                c.slots[i].clone()
            }
        })
    }

    /// References to EVERY open descriptor, same numbers and flags (`fork`:
    /// the child shares all open files with the parent, unlike `spawn`'s fds
    /// 0/1/2). The returned handle owns a new, independent table.
    pub fn clone_all(&self) -> FdTable {
        let Some(core) = &self.core else {
            return FdTable::new();
        };
        let c = core.borrow();
        FdTable {
            core: Some(Rc::new(RefCell::new(FdCore {
                slots: c.slots.clone(),
                cloexec: c.cloexec,
            }))),
        }
    }

    /// A counted reference to the open file behind `fd`.
    pub fn get(&self, fd: u64) -> Result<FileRef, &'static str> {
        let Some(core) = &self.core else {
            return Err("fd: closed descriptor");
        };
        let c = core.borrow();
        match c.slots.get(fd as usize) {
            Some(Some(f)) => Ok(f.clone()),
            Some(None) => Err("fd: closed descriptor"),
            None => Err("fd: bad descriptor"),
        }
    }

    /// A counted reference to the open file behind `fd` (wait_any readiness
    /// and poll scans; the `Rc` clone keeps the open file alive after the
    /// table borrow ends).
    pub fn peek(&self, fd: u64) -> Option<FileRef> {
        let core = self.core.as_ref()?;
        let c = core.borrow();
        c.slots.get(fd as usize)?.clone()
    }

    /// Remove `fd` from the table and hand its reference to the caller, who
    /// must `release` it (outside any table borrow).
    pub fn take(&mut self, fd: u64) -> Result<FileRef, &'static str> {
        let core = self.ensure_core();
        let mut c = core.borrow_mut();
        match c.slots.get_mut(fd as usize) {
            Some(slot) => {
                let f = slot.take().ok_or("fd: closed descriptor")?;
                c.cloexec &= !(1u64 << fd);
                Ok(f)
            }
            None => Err("fd: bad descriptor"),
        }
    }

    /// `dup`: another fd (the lowest free one) for the same open file; the
    /// new descriptor's flag is clear.
    pub fn dup(&mut self, old: u64) -> Result<u64, &'static str> {
        let f = self.get(old)?;
        let core = self.ensure_core();
        let mut c = core.borrow_mut();
        for i in 0..MAX_FDS {
            if c.slots[i].is_none() {
                c.slots[i] = Some(f);
                c.cloexec &= !(1u64 << i);
                return Ok(i as u64);
            }
        }
        Err("fd: no free descriptor")
    }

    /// `dup2`: make `new` refer to `old`'s open file and clear `new`'s flag.
    /// Returns `new` and the reference `new` held before (the caller must
    /// `release` it). `old == new` changes nothing (POSIX: the flag stays).
    pub fn dup2(&mut self, old: u64, new: u64) -> Result<(u64, Option<FileRef>), &'static str> {
        let f = self.get(old)?;
        if new as usize >= MAX_FDS {
            return Err("fd: bad descriptor");
        }
        if old == new {
            return Ok((new, None));
        }
        let core = self.ensure_core();
        let mut c = core.borrow_mut();
        let displaced = c.slots[new as usize].replace(f);
        c.cloexec &= !(1u64 << new);
        Ok((new, displaced))
    }

    /// Put `f` into the first free file descriptor (3 and up).
    fn install(&mut self, f: FileRef, cloexec: bool) -> Result<u64, &'static str> {
        let core = self.ensure_core();
        let mut c = core.borrow_mut();
        for i in FIRST_FILE_FD..MAX_FDS {
            if c.slots[i].is_none() {
                c.slots[i] = Some(f);
                c.cloexec = if cloexec {
                    c.cloexec | (1u64 << i)
                } else {
                    c.cloexec & !(1u64 << i)
                };
                return Ok(i as u64);
            }
        }
        Err("fd: no free descriptor")
    }

    /// True when a file descriptor 3 or above is free (accept checks this
    /// before dequeuing a completed connection so nothing is consumed).
    pub fn has_free_file_fd(&self) -> bool {
        let Some(core) = &self.core else {
            return false;
        };
        let c = core.borrow();
        c.slots[FIRST_FILE_FD..].iter().any(|s| s.is_none())
    }

    /// Put a new open file into the first free descriptor (3 and up) with
    /// `cloexec` applied; on failure it is handed back so the caller drops it
    /// outside the borrow.
    pub fn install_new(&mut self, f: FileRef, cloexec: bool) -> Result<u64, FileRef> {
        let core = self.ensure_core();
        let mut c = core.borrow_mut();
        let slot = (FIRST_FILE_FD..MAX_FDS).find(|&i| c.slots[i].is_none());
        match slot {
            Some(i) => {
                c.slots[i] = Some(f);
                c.cloexec = if cloexec {
                    c.cloexec | (1u64 << i)
                } else {
                    c.cloexec & !(1u64 << i)
                };
                Ok(i as u64)
            }
            None => Err(f),
        }
    }

    /// Install both ends of a pipe in the two lowest free descriptors (any
    /// number, 0 included), with `cloexec` set on both; nothing is installed
    /// unless both fit.
    ///
    /// On failure the ends are handed back so the caller drops them outside
    /// the table borrow (dropping a pipe end wakes processes).
    pub fn install_pipe(
        &mut self,
        r: FileRef,
        w: FileRef,
        cloexec: bool,
    ) -> Result<(u64, u64), (FileRef, FileRef)> {
        self.install_pair(r, w, cloexec)
    }

    /// Install two open files in the two lowest free descriptors (any number,
    /// 0 included) with `cloexec` set on both; nothing is installed unless
    /// both fit. Used by `pipe` and `pty_open`.
    pub fn install_pair(
        &mut self,
        r: FileRef,
        w: FileRef,
        cloexec: bool,
    ) -> Result<(u64, u64), (FileRef, FileRef)> {
        let core = self.ensure_core();
        let mut c = core.borrow_mut();
        let mut free = (0..MAX_FDS).filter(|&i| c.slots[i].is_none());
        let (Some(a), Some(b)) = (free.next(), free.next()) else {
            return Err((r, w));
        };
        c.slots[a] = Some(r);
        c.slots[b] = Some(w);
        for i in [a, b] {
            c.cloexec = if cloexec {
                c.cloexec | (1u64 << i)
            } else {
                c.cloexec & !(1u64 << i)
            };
        }
        Ok((a as u64, b as u64))
    }

    /// `fd`'s descriptor flags (`FD_CLOEXEC` or 0), or an error for a closed
    /// or out-of-range descriptor (`fcntl` `F_GETFD`).
    pub fn get_flags(&self, fd: u64) -> Result<u64, &'static str> {
        let Some(core) = &self.core else {
            return Err("fd: closed descriptor");
        };
        let c = core.borrow();
        match c.slots.get(fd as usize) {
            Some(Some(_)) => Ok(if c.cloexec & (1u64 << fd) != 0 {
                FD_CLOEXEC
            } else {
                0
            }),
            Some(None) => Err("fd: closed descriptor"),
            None => Err("fd: bad descriptor"),
        }
    }

    /// Set `fd`'s descriptor flags (`fcntl` `F_SETFD`). `flags` must be 0 or
    /// `FD_CLOEXEC`; a closed/out-of-range descriptor or any other bit is an
    /// error and changes nothing.
    pub fn set_flags(&mut self, fd: u64, flags: u64) -> Result<(), &'static str> {
        if flags & !FD_CLOEXEC != 0 {
            return Err("fd: bad descriptor flags");
        }
        let core = self.ensure_core();
        let mut c = core.borrow_mut();
        match c.slots.get(fd as usize) {
            Some(Some(_)) => {
                c.cloexec = if flags & FD_CLOEXEC != 0 {
                    c.cloexec | (1u64 << fd)
                } else {
                    c.cloexec & !(1u64 << fd)
                };
                Ok(())
            }
            Some(None) => Err("fd: closed descriptor"),
            None => Err("fd: bad descriptor"),
        }
    }

    /// Remove every close-on-exec descriptor and hand the references to the
    /// caller, who must `release` them outside any table borrow (`exec`).
    /// Returns them by value, so no allocation is needed.
    pub fn take_cloexec(&mut self) -> [Option<FileRef>; MAX_FDS] {
        let mut taken: [Option<FileRef>; MAX_FDS] = [const { None }; MAX_FDS];
        let Some(core) = &self.core else {
            return taken;
        };
        let mut c = core.borrow_mut();
        for i in 0..MAX_FDS {
            if c.cloexec & (1u64 << i) != 0 {
                taken[i] = c.slots[i].take();
            }
        }
        c.cloexec = 0;
        taken
    }

    /// Open a file and return its descriptor. `Read` also accepts a
    /// directory, becoming a `FileKind::Dir` snapshot of `vfs::list` without
    /// `.`/`..`; the writable modes open a regular file only (a missing file
    /// is created on disk right away, so errors surface here).
    pub fn open_file(
        &mut self,
        path: &str,
        mode: crate::vfs::OpenMode,
        cloexec: bool,
    ) -> Result<u64, &'static str> {
        if !self.has_free_file_fd() {
            return Err("fd: no free descriptor");
        }
        let kind = match mode {
            crate::vfs::OpenMode::Read => {
                match crate::vfs::open(path, crate::vfs::OpenMode::Read) {
                    Ok(file) => FileKind::File { file },
                    Err(_) => {
                        let list = crate::vfs::list(path).ok_or("fd: cannot open path")?;
                        let mut entries = Vec::with_capacity(list.len());
                        for (name, size, is_dir) in &list {
                            if name == "." || name == ".." {
                                continue;
                            }
                            let mut e = DirEnt::EMPTY;
                            e.size = *size;
                            e.kind = if *is_dir { KIND_DIR } else { KIND_FILE };
                            let n = core::cmp::min(name.len(), DIRENT_NAME_MAX);
                            e.name[..n].copy_from_slice(&name.as_bytes()[..n]);
                            e.name_len = n as u8;
                            entries.push(e);
                        }
                        FileKind::Dir { entries, pos: 0 }
                    }
                }
            }
            crate::vfs::OpenMode::Write {
                create,
                trunc,
                append,
                excl,
            } => FileKind::File {
                file: crate::vfs::open(
                    path,
                    crate::vfs::OpenMode::Write {
                        create,
                        trunc,
                        append,
                        excl,
                    },
                )
                .map_err(|_| "fd: cannot open path")?,
            },
            crate::vfs::OpenMode::ReadWrite {
                create,
                trunc,
                append,
                excl,
            } => FileKind::File {
                file: crate::vfs::open(
                    path,
                    crate::vfs::OpenMode::ReadWrite {
                        create,
                        trunc,
                        append,
                        excl,
                    },
                )
                .map_err(|_| "fd: cannot open path")?,
            },
        };
        self.install(new_ref(kind), cloexec)
    }
}

impl OpenFile {
    /// `fcntl(F_GETFL)`: access mode plus `O_APPEND` for this open file.
    pub fn getfl(&self) -> Result<u64, &'static str> {
        let k = self.kind.try_borrow().map_err(|_| "fd: busy")?;
        let (mode, append) = match &*k {
            FileKind::File { file } => (file.access_mode(), file.append()),
            FileKind::Dir { .. } | FileKind::Stdin | FileKind::PipeRead(_) => {
                (O_RDONLY, self.append.get())
            }
            FileKind::Stdout | FileKind::Stderr | FileKind::PipeWrite(_) => {
                (O_WRONLY, self.append.get())
            }
            FileKind::Udp { .. }
            | FileKind::TcpConn(_)
            | FileKind::TcpListener(_)
            | FileKind::PtyMaster(_)
            | FileKind::PtySlave(_) => (O_RDWR, self.append.get()),
        };
        Ok(mode | if append { O_APPEND } else { 0 })
    }

    /// `fcntl(F_SETFL)`: set status flags. Only `O_APPEND` is accepted (0
    /// clears it); any other bit is rejected without changing anything.
    pub fn setfl(&self, flags: u64) -> Result<(), &'static str> {
        if flags & !O_APPEND != 0 {
            return Err("fd: bad status flags");
        }
        let on = flags & O_APPEND != 0;
        let mut k = self.kind.try_borrow_mut().map_err(|_| "fd: busy")?;
        match &mut *k {
            FileKind::File { file } => file.set_append(on),
            _ => self.append.set(on),
        }
        Ok(())
    }

    /// `SYS_FTRUNCATE`: change the size of a writable regular FAT/tmpfs file.
    pub fn truncate(&self, len: u64) -> Result<(), &'static str> {
        let mut k = self.kind.try_borrow_mut().map_err(|_| "fd: busy")?;
        match &mut *k {
            FileKind::File { file } => file.truncate(len).map_err(|_| "fd: truncate failed"),
            _ => Err("fd: not a regular file"),
        }
    }

    /// `SYS_FSYNC`: flush this descriptor's persistent state (no-op for
    /// descriptors without a backing filesystem).
    pub fn fsync(&self) -> Result<(), &'static str> {
        let mut k = self.kind.try_borrow_mut().map_err(|_| "fd: busy")?;
        match &mut *k {
            FileKind::File { file } => file.fsync().map_err(|_| "fd: fsync failed"),
            _ => Ok(()),
        }
    }

    /// `SYS_FSTATX`: metadata of this descriptor. Regular files delegate to
    /// the VFS handle; a directory snapshot reports KIND_DIR/size 0/mtime 0;
    /// every other kind (std fds, pipes, pty, sockets) is `None` (-1).
    pub fn statx(&self) -> Option<(u64, bool, u64)> {
        let k = self.kind.try_borrow().ok()?;
        match &*k {
            FileKind::File { file } => file.statx(),
            FileKind::Dir { .. } => Some((0, true, 0)),
            _ => None,
        }
    }

    /// Deliver up to `max` directory entries of a directory descriptor as raw
    /// `DirEnt` bytes to `deliver`; they are consumed only when `deliver`
    /// returns true (so a failed copy can be retried). Returns the number of
    /// entries delivered (0 at the end of the directory).
    pub fn getdents(
        &self,
        max: usize,
        deliver: impl FnOnce(&[u8]) -> bool,
    ) -> Result<usize, &'static str> {
        let mut k = self.kind.borrow_mut();
        match &mut *k {
            FileKind::Dir { entries, pos } => {
                let end = core::cmp::min(entries.len(), *pos + max);
                let ents = &entries[*pos..end];
                if ents.is_empty() {
                    return Ok(0);
                }
                // SAFETY: `DirEnt` is `repr(C)` with no padding (size asserted
                // in `common`), so all its bytes are initialized.
                let bytes = unsafe {
                    core::slice::from_raw_parts(
                        ents.as_ptr() as *const u8,
                        core::mem::size_of_val(ents),
                    )
                };
                if !deliver(bytes) {
                    return Err("fd: bad buffer");
                }
                let n = end - *pos;
                *pos = end;
                Ok(n)
            }
            _ => Err("fd: not a directory"),
        }
    }

    /// The socket slot when this is a UDP socket.
    pub fn udp_sock(&self) -> Option<usize> {
        match self.kind.try_borrow().ok().as_deref() {
            Some(FileKind::Udp { sock }) => Some(*sock),
            _ => None,
        }
    }

    /// The TCP connection slot when this is a stream connection endpoint.
    pub fn tcp_conn(&self) -> Option<u8> {
        match self.kind.try_borrow().ok().as_deref() {
            Some(FileKind::TcpConn(c)) => Some(*c),
            _ => None,
        }
    }

    /// The TCP listener slot when this is a listening stream endpoint.
    pub fn tcp_listener(&self) -> Option<u8> {
        match self.kind.try_borrow().ok().as_deref() {
            Some(FileKind::TcpListener(l)) => Some(*l),
            _ => None,
        }
    }

    /// Turn a bound, closed stream endpoint into a listener.
    pub fn tcp_listen(&self, backlog: u8) -> Result<(), &'static str> {
        let mut k = self.kind.borrow_mut();
        match &mut *k {
            FileKind::TcpConn(conn) => {
                let c = *conn;
                let li = crate::tcp::listen(c, backlog).ok_or("fd: cannot listen")?;
                *k = FileKind::TcpListener(li);
                Ok(())
            }
            _ => Err("fd: not a stream socket"),
        }
    }

    /// Readiness of any socket descriptor for `SYS_WAIT_ANY` and validation
    /// (`Some` for UDP, TCP stream or TCP listener; `None` for other kinds).
    pub fn socket_ready(&self) -> Option<bool> {
        let k = self.kind.try_borrow().ok()?;
        match &*k {
            FileKind::Udp { sock } => Some(crate::net::recv_ready(*sock)),
            FileKind::TcpConn(c) => Some(crate::tcp::read_ready(*c)),
            FileKind::TcpListener(l) => Some(crate::tcp::accept_ready(*l)),
            _ => None,
        }
    }

    /// True for a write end whose `write` may return a partial count or block
    /// (pipes, pty ends and TCP stream connections).
    pub fn is_stream_write(&self) -> bool {
        matches!(
            self.kind.try_borrow().ok().as_deref(),
            Some(
                FileKind::PipeWrite(_)
                    | FileKind::PtyMaster(_)
                    | FileKind::PtySlave(_)
                    | FileKind::TcpConn(_)
            )
        )
    }

    /// The tty a readable handle talks to: fd-0 stdin or a readable `/dev/tty`
    /// (console), or the pty slave.
    pub fn tty_input_kind(&self) -> Option<crate::tty::TtyKind> {
        let k = self.kind.try_borrow().ok()?;
        match &*k {
            FileKind::Stdin => Some(crate::tty::TtyKind::Console),
            FileKind::File { file } if file.console_input() => Some(crate::tty::TtyKind::Console),
            FileKind::PtySlave(idx) => Some(crate::tty::TtyKind::Pty(*idx)),
            _ => None,
        }
    }

    /// A pipe read end: `(pipe id, ready)` where ready means data is queued
    /// or every writer has closed (EOF). `None` for any other descriptor.
    pub fn pipe_read_info(&self) -> Option<(u64, bool)> {
        let k = self.kind.try_borrow().ok()?;
        let FileKind::PipeRead(p) = &*k else {
            return None;
        };
        let pp = p.try_borrow().ok()?;
        Some((pp.id, pp.len > 0 || pp.writers == 0))
    }

    /// Readiness of this descriptor for `SYS_POLL`: computes the `revents`
    /// bits for `events` without consuming anything or allocating. `console`
    /// supplies the console tty attributes/editor; `console_allowed` is false
    /// for a background process that the fd-0 foreground gate would reject.
    pub fn poll_revents(
        &self,
        events: i16,
        console: &crate::tty::Tty,
        console_allowed: bool,
    ) -> i16 {
        let Ok(k) = self.kind.try_borrow() else {
            return POLLERR;
        };
        let mut rev = 0i16;
        match &*k {
            FileKind::Stdin => {
                if console_allowed && console_ready(console) && events & POLLIN != 0 {
                    rev |= POLLIN;
                }
            }
            FileKind::Stdout | FileKind::Stderr => {
                if events & POLLOUT != 0 {
                    rev |= POLLOUT;
                }
            }
            FileKind::File { file } => {
                if file.console_input() {
                    if console_allowed && console_ready(console) && events & POLLIN != 0 {
                        rev |= POLLIN;
                    }
                } else if file.console_output() {
                    if events & POLLOUT != 0 {
                        rev |= POLLOUT;
                    }
                } else {
                    // Regular files, tmpfs, procfs, devfs null/zero and
                    // directory snapshots never block: readable/writable by
                    // direction.
                    if file.is_readable() && events & POLLIN != 0 {
                        rev |= POLLIN;
                    }
                    if file.is_writable() && events & POLLOUT != 0 {
                        rev |= POLLOUT;
                    }
                }
            }
            FileKind::Dir { .. } => {
                if events & POLLIN != 0 {
                    rev |= POLLIN;
                }
            }
            FileKind::PipeRead(p) => {
                if let Ok(pp) = p.try_borrow() {
                    if (pp.len > 0 || pp.writers == 0) && events & POLLIN != 0 {
                        rev |= POLLIN;
                    }
                    if pp.writers == 0 {
                        rev |= POLLHUP;
                    }
                } else {
                    rev |= POLLERR;
                }
            }
            FileKind::PipeWrite(p) => {
                if let Ok(pp) = p.try_borrow() {
                    if pp.readers == 0 {
                        rev |= POLLERR | POLLHUP;
                    } else if pp.len < PIPE_CAP && events & POLLOUT != 0 {
                        rev |= POLLOUT;
                    }
                } else {
                    rev |= POLLERR;
                }
            }
            FileKind::Udp { sock } => rev |= crate::net::poll_socket(*sock, events),
            FileKind::TcpConn(conn) => rev |= crate::tcp::poll_conn(*conn, events),
            FileKind::TcpListener(l) => rev |= crate::tcp::poll_listener(*l, events),
            FileKind::PtyMaster(idx) => rev |= crate::pty::poll_master(*idx, events),
            FileKind::PtySlave(idx) => rev |= crate::pty::poll_slave(*idx, events),
        }
        rev
    }

    /// True for console output: stdout/stderr and a writable `/dev/tty`.
    pub fn is_console(&self) -> bool {
        match &*self.kind.borrow() {
            FileKind::Stdout | FileKind::Stderr => true,
            FileKind::File { file } => file.console_output(),
            _ => false,
        }
    }

    /// True only for the fd-0 console stdin object (`tcsetpgrp`'s check).
    pub fn is_stdin(&self) -> bool {
        matches!(&*self.kind.borrow(), FileKind::Stdin)
    }

    /// Read up to `dst.len()` bytes. Stdin without a complete line and an
    /// empty pipe with writers report `Io::Block` (nothing consumed).
    /// Descriptor 0 otherwise returns at a newline or a full buffer; FAT
    /// descriptors return a short count at EOF (0); a pipe returns what is
    /// queued, 0 once empty with no writers.
    pub fn read(&self, dst: &mut [u8]) -> Result<Io, &'static str> {
        if dst.is_empty() {
            return Ok(Io::Done(0));
        }
        let mut k = self.kind.borrow_mut();
        match &mut *k {
            FileKind::PtyMaster(idx) => Ok(crate::pty::master_read(*idx, dst)),
            FileKind::PtySlave(idx) => Ok(crate::pty::slave_read(*idx, dst)),
            FileKind::TcpConn(conn) => crate::tcp::read(*conn, dst),
            FileKind::Stdin => {
                if crate::process::console_tty().canonical() {
                    return Ok(read_canonical(dst));
                }
                Ok(read_raw(dst))
            }
            FileKind::File { file } => {
                // A readable `/dev/tty` is the console input behind the same
                // line discipline as fd 0. Canonical mode shares the tty
                // editor; the byte-oriented path keeps the old wait/wake.
                if file.console_input() {
                    if crate::process::console_tty().canonical() {
                        return Ok(read_canonical(dst));
                    }
                    return Ok(read_raw(dst));
                }
                match file.read(dst) {
                    Ok(n) => Ok(Io::Done(n)),
                    Err(crate::vfs::VfsError::NotReadable) => Err("fd: write-only descriptor"),
                    Err(_) => Err("fd: file read failed"),
                }
            }
            FileKind::PipeRead(p) => {
                let mut pp = p.borrow_mut();
                if pp.len > 0 {
                    let n = core::cmp::min(dst.len(), pp.len);
                    let first = core::cmp::min(n, PIPE_CAP - pp.head);
                    dst[..first].copy_from_slice(&pp.buf[pp.head..pp.head + first]);
                    dst[first..n].copy_from_slice(&pp.buf[..n - first]);
                    pp.head = (pp.head + n) % PIPE_CAP;
                    pp.len -= n;
                    let id = pp.id;
                    drop(pp);
                    crate::process::wake_pipe(id, true); // space for writers
                    Ok(Io::Done(n))
                } else if pp.writers == 0 {
                    Ok(Io::Done(0)) // EOF
                } else {
                    Ok(Io::Block(Wait::PipeRead(pp.id)))
                }
            }
            FileKind::Stdout | FileKind::Stderr => Err("fd: not readable"),
            FileKind::Dir { .. } => Err("fd: is a directory"),
            FileKind::PipeWrite(_) => Err("fd: write end of a pipe"),
            FileKind::TcpListener(_) => Err("fd: not readable"),
            FileKind::Udp { .. } => Err("fd: socket (use recvfrom)"),
        }
    }

    /// Write `src`: stdout/stderr through the serial + console path; a
    /// writable FAT file into its buffer; a pipe as much as fits (a partial
    /// count), `Io::Block` when it is full and has readers, an error when it
    /// has none.
    pub fn write(&self, src: &[u8]) -> Result<Io, &'static str> {
        let mut k = self.kind.borrow_mut();
        match &mut *k {
            FileKind::PtyMaster(idx) => crate::pty::master_write(*idx, src),
            FileKind::PtySlave(idx) => crate::pty::slave_write(*idx, src),
            FileKind::TcpConn(conn) => crate::tcp::write(*conn, src),
            FileKind::Stdout | FileKind::Stderr => {
                print_bytes(src);
                Ok(Io::Done(src.len()))
            }
            FileKind::File { file } => match file.write(src) {
                Ok(n) => Ok(Io::Done(n)),
                Err(crate::vfs::VfsError::NotWritable) => Err("fd: file is read-only"),
                Err(_) => Err("fd: file write failed"),
            },
            FileKind::PipeWrite(p) => {
                let mut pp = p.borrow_mut();
                if src.is_empty() {
                    return Ok(Io::Done(0));
                }
                if pp.readers == 0 {
                    // POSIX: a write with no reader raises SIGPIPE; the
                    // disposition decides whether the caller dies (default
                    // 141), runs a handler, or just receives -1 (ignored or
                    // blocked).
                    crate::process::post_sigpipe();
                    return Err("fd: broken pipe");
                }
                let space = PIPE_CAP - pp.len;
                if space == 0 {
                    return Ok(Io::Block(Wait::PipeWrite(pp.id)));
                }
                let n = core::cmp::min(space, src.len());
                let tail = (pp.head + pp.len) % PIPE_CAP;
                let first = core::cmp::min(n, PIPE_CAP - tail);
                pp.buf[tail..tail + first].copy_from_slice(&src[..first]);
                pp.buf[..n - first].copy_from_slice(&src[first..n]);
                pp.len += n;
                let id = pp.id;
                drop(pp);
                crate::process::wake_pipe(id, false); // data for readers
                Ok(Io::Done(n))
            }
            FileKind::Dir { .. } => Err("fd: file is read-only"),
            FileKind::Stdin => Err("fd: not writable"),
            FileKind::PipeRead(_) => Err("fd: read end of a pipe"),
            FileKind::TcpListener(_) => Err("fd: not writable"),
            FileKind::Udp { .. } => Err("fd: socket (use sendto)"),
        }
    }

    /// Reposition a FAT descriptor. `offset` is an unsigned byte count added
    /// to the chosen origin; the result must lie within the file. Pipes and
    /// everything else are not seekable.
    pub fn lseek(&self, offset: u64, whence: u64) -> Result<u64, &'static str> {
        let mut k = self.kind.borrow_mut();
        match &mut *k {
            FileKind::File { file } => file.lseek(offset, whence).map_err(|_| "fd: seek failed"),
            _ => Err("fd: not seekable"),
        }
    }

    /// Make a writable file's metadata durable (the backend's commit; a no-op
    /// for everything else and when nothing changed). The file counts as clean
    /// afterwards even when the commit failed: the error is reported once,
    /// not retried at drop.
    fn flush(&self) -> Result<(), &'static str> {
        let mut k = self.kind.borrow_mut();
        match &mut *k {
            FileKind::File { file } => file.commit().map_err(|_| "vfs: commit failed"),
            _ => Ok(()),
        }
    }
}

impl Drop for OpenFile {
    /// Last reference gone: flush a writable file (errors are logged: there
    /// is nobody left to report them to), or close a pipe end and wake the
    /// other side. Runs in syscall context or at process termination, never in an
    /// interrupt handler's own work (see the module notes).
    fn drop(&mut self) {
        if let Err(e) = self.flush() {
            crate::print!("[os] fd: flush at teardown failed: {}\n", e);
        }
        match self.kind.get_mut() {
            FileKind::PipeRead(p) => {
                let id = {
                    let mut pp = p.borrow_mut();
                    pp.readers -= 1;
                    pp.id
                };
                crate::process::wake_pipe(id, true); // writers must see -1
            }
            FileKind::PipeWrite(p) => {
                let id = {
                    let mut pp = p.borrow_mut();
                    pp.writers -= 1;
                    pp.id
                };
                crate::process::wake_pipe(id, false); // readers must see EOF
            }
            FileKind::File { file } => {
                if file.close().is_err() {
                    crate::print!("[os] fd: close failed: vfs: close failed\n");
                }
            }
            FileKind::Udp { sock } => crate::net::close(*sock),
            FileKind::TcpConn(conn) => crate::tcp::close_conn(*conn),
            FileKind::TcpListener(listener) => crate::tcp::close_listener(*listener),
            FileKind::PtyMaster(idx) => crate::pty::master_closed(*idx),
            FileKind::PtySlave(idx) => crate::pty::slave_closed(*idx),
            _ => {}
        }
    }
}

/// Non-consuming console input readiness for `poll`: canonical mode needs a
/// complete line (`editor_ready` or a queued terminator), raw mode mirrors
/// `read_raw`'s VMIN/VTIME conditions (VMIN=0/VTIME=0 returns 0 at once, so
/// it is always readable).
fn console_ready(t: &crate::tty::Tty) -> bool {
    let term = t.termios();
    let isig = term.lflag & ISIG != 0;
    if t.canonical() {
        t.editor_ready() || crate::keyboard::canonical_ready(isig, term.cc[VEOF])
    } else {
        let vmin = term.cc[VMIN] as usize;
        let vtime = term.cc[VTIME] as u64;
        if vmin == 0 {
            vtime == 0 || crate::keyboard::input_ready(1, isig)
        } else {
            crate::keyboard::input_ready(vmin, isig)
        }
    }
}

/// One canonical console read: a completed line/EOF, or the unchanged
/// `Wait::Stdin` block (the syscall rewinds and re-executes after a wake).
/// The tty editor keeps a partial line across those re-executions.
fn read_canonical(dst: &mut [u8]) -> Io {
    if dst.is_empty() {
        return Io::Done(0);
    }
    match crate::process::console_tty().read(dst) {
        Some(n) => Io::Done(n),
        None => Io::Block(Wait::Stdin),
    }
}

/// Byte-oriented console read. A raw tty with `ECHO` set echoes each consumed
/// byte through the console sink (the byte-oriented path has no editor to do
/// it). ETX terminates the read only when `ISIG` is on.
///
/// `VMIN`/`VTIME`: `VMIN>0,VTIME=0` waits for `min(VMIN,len)` bytes
/// (`Wait::Stdin`); `VMIN=0,VTIME>0` waits for the first byte or a stored
/// deadline (`Wait::TtyTimeout`), then returns what is available or 0;
/// `VMIN=0,VTIME=0` returns 0 at once with no input. The deadline is stored
/// in the tty so a syscall restart after a wake cannot extend it.
fn read_raw(dst: &mut [u8]) -> Io {
    if dst.is_empty() {
        return Io::Done(0);
    }
    let t = crate::process::console_tty();
    let term = t.termios();
    let isig = term.lflag & ISIG != 0;
    let vmin = term.cc[VMIN] as usize;
    let vtime = term.cc[VTIME] as u64;
    if vmin == 0 {
        if !crate::keyboard::input_ready(1, isig) {
            if vtime == 0 {
                t.clear_raw_deadline();
                return Io::Done(0);
            }
            let now = crate::timer::ticks();
            let until_tick = if t.raw_deadline() == 0 {
                let d = now + vtime * 10; // VTIME is 100 ms; the tick is 10 ms
                t.set_raw_deadline(d);
                d
            } else {
                t.raw_deadline()
            };
            if until_tick <= now {
                t.clear_raw_deadline();
                return Io::Done(0);
            }
            return Io::Block(Wait::TtyTimeout { until_tick });
        }
    } else {
        let want = core::cmp::min(vmin, dst.len());
        if !crate::keyboard::input_ready(want, isig) {
            t.clear_raw_deadline();
            return Io::Block(Wait::Stdin);
        }
    }
    let limit = if vmin == 0 {
        dst.len()
    } else {
        core::cmp::min(vmin, dst.len())
    };
    let echo = term.lflag & ECHO != 0;
    let mut n = 0;
    while let Some(b) = crate::keyboard::pop() {
        dst[n] = b;
        n += 1;
        if echo {
            print_bytes(&[b]);
        }
        if b == b'\n' || (isig && b == crate::keyboard::CTRL_C) || n == limit {
            break;
        }
    }
    t.clear_raw_deadline();
    Io::Done(n)
}

/// Emit raw user bytes. The serial side writes valid UTF-8 as a string and
/// falls back to raw bytes for a split/invalid chunk (so multibyte output
/// split across write calls still reaches the serial log byte-exactly). The
/// console always receives the bytes through the persistent UTF-8/VT parser,
/// which reassembles scalars split across writes and renders malformed bytes
/// as U+FFFD. User output bypasses the kernel log ring (`/proc/dmesg`).
pub(crate) fn print_bytes(bytes: &[u8]) {
    match core::str::from_utf8(bytes) {
        Ok(s) => crate::serial::write_str_user(s),
        Err(_) => {
            for &b in bytes {
                crate::serial::write_byte_user(b);
            }
        }
    }
    crate::console::write_bytes(bytes);
}
