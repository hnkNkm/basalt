//! `/tmp`: a fixed inode table with file data in frame-allocator pages.
//!
//! 16 inodes (inode 0 is the mount root directory), names of at most 63 bytes
//! (validated by `kcore::tmpfs`), nested directories by parent index. A file
//! owns up to 64 pages (256 KiB) and the whole filesystem up to 256 pages
//! (1 MiB); pages are allocated on the first write and freed on truncate, on
//! unlink without an open handle, on the last close of an unlinked file, and
//! when an inode is reused. File data never goes into the kernel heap.
//!
//! All operations run under the BKL in syscall/teardown context (never IRQ):
//! pages are zeroed through the physmap, and `close`/`unlink` may free frames
//! (invariants 11/12).

use crate::frames::{alloc_frame, free_frame};
use crate::vfs::VfsError;
use alloc::string::String;
use alloc::vec::Vec;
use common::{PAGE_SIZE, PHYSMAP_BASE};
use kcore::tmpfs::{valid_name, write_capacity, FILE_MAX, MAX_PAGES, NAME_MAX};

pub const MAX_NODES: usize = 16;
/// 256 frames = 1 MiB across the whole tmpfs.
pub const MAX_TOTAL_PAGES: usize = 256;
const ROOT: usize = 0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Free,
    File,
    Dir,
}

#[derive(Clone, Copy)]
struct Node {
    kind: Kind,
    parent: u8,
    name: [u8; NAME_MAX],
    name_len: u8,
    size: u64,
    /// UTC Unix seconds; set on create/write/truncate and by `utime`.
    mtime: u64,
    /// Physical frame of each populated page (0 = none; frames fit u32).
    pages: [u32; MAX_PAGES],
    opens: u16,
    /// The directory entry is gone; pages/inode live until the last close.
    unlinked: bool,
}

const EMPTY: Node = Node {
    kind: Kind::Free,
    parent: 0,
    name: [0; NAME_MAX],
    name_len: 0,
    size: 0,
    mtime: 0,
    pages: [0u32; MAX_PAGES],
    opens: 0,
    unlinked: false,
};

static mut NODES: [Node; MAX_NODES] = [EMPTY; MAX_NODES];
static mut TOTAL_PAGES: usize = 0;

#[allow(clippy::deref_addrof)] // static-mut accessor uses &raw, never a plain reference
fn nodes() -> &'static mut [Node; MAX_NODES] {
    // SAFETY: all access is under the BKL.
    unsafe { &mut *(&raw mut NODES) }
}

fn total_pages() -> usize {
    // SAFETY: under the BKL.
    unsafe { core::ptr::addr_of!(TOTAL_PAGES).read() }
}

fn set_total_pages(n: usize) {
    // SAFETY: under the BKL.
    unsafe {
        core::ptr::addr_of_mut!(TOTAL_PAGES).write(n);
    }
}

/// Reset the filesystem to an empty root directory (boot; also the mount).
pub fn init() {
    let ns = nodes();
    for n in ns.iter_mut() {
        *n = EMPTY;
    }
    ns[ROOT] = Node {
        kind: Kind::Dir,
        ..EMPTY
    };
    set_total_pages(0);
}

fn find_child(dir: usize, name: &[u8]) -> Option<usize> {
    let ns = nodes();
    for (i, n) in ns.iter().enumerate().skip(1) {
        if n.kind != Kind::Free
            && !n.unlinked
            && n.parent as usize == dir
            && &n.name[..n.name_len as usize] == name
        {
            return Some(i);
        }
    }
    None
}

fn free_node_slot(idx: usize) {
    let mut total = total_pages();
    {
        let n = &mut nodes()[idx];
        for page in n.pages.iter_mut() {
            if *page != 0 {
                free_frame(u64::from(*page));
                total = total.saturating_sub(1);
                *page = 0;
            }
        }
        *n = EMPTY;
    }
    set_total_pages(total);
}

fn free_pages(idx: usize) {
    let mut total = total_pages();
    {
        let n = &mut nodes()[idx];
        for page in n.pages.iter_mut() {
            if *page != 0 {
                free_frame(u64::from(*page));
                total = total.saturating_sub(1);
                *page = 0;
            }
        }
        n.size = 0;
    }
    set_total_pages(total);
}

fn parent_and_name(path: &str) -> Option<(&str, &str)> {
    let last = path.rfind('/')?;
    let name = &path[last + 1..];
    if name.is_empty() {
        return None;
    }
    let parent = if last == 0 { "/" } else { &path[..last] };
    Some((parent, name))
}

fn resolve_dir(path: &str) -> Option<usize> {
    let mut cur = ROOT;
    for comp in path.split('/') {
        if comp.is_empty() {
            continue;
        }
        if !valid_name(comp.as_bytes()) {
            return None;
        }
        let i = find_child(cur, comp.as_bytes())?;
        if nodes()[i].kind != Kind::Dir {
            return None;
        }
        cur = i;
    }
    Some(cur)
}

fn resolve(path: &str) -> Option<usize> {
    if path == "/" || path.is_empty() {
        return Some(ROOT);
    }
    let (parent, name) = parent_and_name(path)?;
    let dir = resolve_dir(parent)?;
    find_child(dir, name.as_bytes())
}

/// Size, kind and modify time of a path (the root directory has mtime 0).
pub fn statx(path: &str) -> Option<(u64, bool, u64)> {
    let i = resolve(path)?;
    let n = &nodes()[i];
    Some(match n.kind {
        Kind::Dir => (0, true, if i == ROOT { 0 } else { n.mtime }),
        Kind::File => (n.size, false, n.mtime),
        Kind::Free => return None,
    })
}

/// Set a regular tmpfs file's modify time; directories and missing paths fail.
pub fn utime(path: &str, unix_secs: u64) -> Result<(), VfsError> {
    let i = resolve(path).ok_or(VfsError::NotFound)?;
    let n = &mut nodes()[i];
    match n.kind {
        Kind::File => {
            n.mtime = unix_secs;
            Ok(())
        }
        Kind::Dir => Err(VfsError::IsDir),
        Kind::Free => Err(VfsError::NotFound),
    }
}

fn now_unix() -> u64 {
    crate::rtc::unix_time()
}

pub fn list(path: &str) -> Option<Vec<(String, u32, bool)>> {
    let dir = resolve_dir(path)?;
    let mut out: Vec<(String, u32, bool)> = Vec::new();
    if dir != ROOT {
        out.push((String::from("."), 0, true));
        out.push((String::from(".."), 0, true));
    }
    let ns = nodes();
    for n in ns.iter().skip(1) {
        if n.kind != Kind::Free && !n.unlinked && n.parent as usize == dir {
            let name = core::str::from_utf8(&n.name[..n.name_len as usize])
                .expect("tmpfs: validated name");
            out.push((
                String::from(name),
                core::cmp::min(n.size, u32::MAX as u64) as u32,
                n.kind == Kind::Dir,
            ));
        }
    }
    Some(out)
}

/// One open tmpfs file/directory inode (only files become handles).
#[derive(Clone, Copy)]
pub struct Handle {
    ino: u8,
}

/// Open/create a file. Directories are `IsDir`; `trunc` frees the old pages;
/// `excl` fails when the name already exists (checked before `trunc` and in
/// the same BKL-atomic operation as creation).
pub fn open(path: &str, create: bool, trunc: bool, excl: bool) -> Result<Handle, VfsError> {
    let (parent, name) = parent_and_name(path).ok_or(VfsError::NotFound)?;
    if !valid_name(name.as_bytes()) {
        return Err(VfsError::Io);
    }
    let dir = resolve_dir(parent).ok_or(VfsError::NotFound)?;
    let idx = match find_child(dir, name.as_bytes()) {
        Some(i) => {
            if excl {
                return Err(VfsError::Io);
            }
            i
        }
        None => {
            if !create {
                return Err(VfsError::NotFound);
            }
            let ns = nodes();
            ns.iter()
                .enumerate()
                .skip(1)
                .find(|(_, n)| n.kind == Kind::Free)
                .map(|(i, _)| i)
                .ok_or(VfsError::Io)?
        }
    };
    if nodes()[idx].kind == Kind::Dir {
        return Err(VfsError::IsDir);
    }
    if create && nodes()[idx].kind == Kind::Free {
        let n = &mut nodes()[idx];
        n.kind = Kind::File;
        n.parent = dir as u8;
        n.name[..name.len()].copy_from_slice(name.as_bytes());
        n.name_len = name.len() as u8;
        n.size = 0;
        n.mtime = now_unix();
        n.opens = 0;
        n.unlinked = false;
    }
    if trunc {
        free_pages(idx);
        nodes()[idx].mtime = now_unix();
    }
    nodes()[idx].opens = nodes()[idx].opens.saturating_add(1);
    Ok(Handle { ino: idx as u8 })
}

pub fn read(h: &Handle, off: u64, dst: &mut [u8]) -> Result<usize, VfsError> {
    let n = &nodes()[h.ino as usize];
    if n.kind != Kind::File {
        return Err(VfsError::Io);
    }
    if off >= n.size || dst.is_empty() {
        return Ok(0);
    }
    let take = core::cmp::min(dst.len() as u64, n.size - off) as usize;
    let mut done = 0;
    while done < take {
        let abs = off + done as u64;
        let idx = (abs / PAGE_SIZE) as usize;
        let po = (abs % PAGE_SIZE) as usize;
        let chunk = core::cmp::min(take - done, PAGE_SIZE as usize - po);
        let phys = n.pages[idx];
        if phys != 0 {
            // SAFETY: a page owned by this file, inside the physmap window.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    (PHYSMAP_BASE + u64::from(phys) + po as u64) as *const u8,
                    dst[done..].as_mut_ptr(),
                    chunk,
                );
            }
        } else {
            dst[done..done + chunk].fill(0);
        }
        done += chunk;
    }
    Ok(take)
}

/// Write at `off <= size`; returns the bytes written (a partial count on the
/// per-file/total page limits or frame OOM), or an error when nothing fits.
pub fn write(h: &Handle, off: u64, src: &[u8]) -> Result<usize, VfsError> {
    if src.is_empty() {
        return Ok(0);
    }
    let idx = h.ino as usize;
    {
        let n = &nodes()[idx];
        if n.kind != Kind::File || off > n.size {
            return Err(VfsError::Io);
        }
    }
    let cap = write_capacity(off, src.len(), MAX_PAGES);
    if cap == 0 {
        return Err(VfsError::Io);
    }
    let mut total = total_pages();
    let mut take = cap;
    let first = (off / PAGE_SIZE) as usize;
    let last = ((off + take as u64 - 1) / PAGE_SIZE) as usize;
    for i in first..=last {
        if nodes()[idx].pages[i] == 0 {
            if total >= MAX_TOTAL_PAGES {
                take = core::cmp::min(take, (i as u64 * PAGE_SIZE - off) as usize);
                break;
            }
            let Some(phys) = alloc_frame() else {
                take = core::cmp::min(take, (i as u64 * PAGE_SIZE - off) as usize);
                break;
            };
            let Ok(frame) = u32::try_from(phys) else {
                free_frame(phys);
                take = core::cmp::min(take, (i as u64 * PAGE_SIZE - off) as usize);
                break;
            };
            // SAFETY: a fresh frame, zeroed through the physmap.
            unsafe {
                core::ptr::write_bytes((PHYSMAP_BASE + phys) as *mut u8, 0, PAGE_SIZE as usize);
            }
            nodes()[idx].pages[i] = frame;
            total += 1;
        }
    }
    if take == 0 {
        set_total_pages(total);
        return Err(VfsError::Io);
    }
    let mut done = 0;
    while done < take {
        let abs = off + done as u64;
        let page = (abs / PAGE_SIZE) as usize;
        let po = (abs % PAGE_SIZE) as usize;
        let chunk = core::cmp::min(take - done, PAGE_SIZE as usize - po);
        let phys = nodes()[idx].pages[page];
        // SAFETY: the page was allocated above (or already existed).
        unsafe {
            core::ptr::copy_nonoverlapping(
                src[done..].as_ptr(),
                (PHYSMAP_BASE + u64::from(phys) + po as u64) as *mut u8,
                chunk,
            );
        }
        done += chunk;
    }
    let n = &mut nodes()[idx];
    if off + take as u64 > n.size {
        n.size = off + take as u64;
    }
    n.mtime = now_unix();
    set_total_pages(total);
    Ok(take)
}

pub fn size(h: &Handle) -> u64 {
    nodes()[h.ino as usize].size
}

/// Zero the bytes in `[start, end)` of a tmpfs file through the physmap.
fn zero_file_bytes(n: &mut Node, start: u64, end: u64) {
    if start >= end {
        return;
    }
    let mut pos = start;
    while pos < end {
        let idx = (pos / PAGE_SIZE) as usize;
        let po = (pos % PAGE_SIZE) as usize;
        let chunk = core::cmp::min(end - pos, PAGE_SIZE - po as u64) as usize;
        let phys = n.pages[idx];
        if phys != 0 {
            // SAFETY: a page owned by this file, inside the physmap window.
            unsafe {
                core::ptr::write_bytes(
                    (PHYSMAP_BASE + u64::from(phys) + po as u64) as *mut u8,
                    0,
                    chunk,
                );
            }
        }
        pos += chunk as u64;
    }
}

fn truncate_node(idx: usize, len: u64) -> Result<(), VfsError> {
    if len > FILE_MAX {
        return Err(VfsError::Io);
    }
    let n = &mut nodes()[idx];
    if n.kind != Kind::File {
        return if n.kind == Kind::Dir {
            Err(VfsError::IsDir)
        } else {
            Err(VfsError::NotFound)
        };
    }
    let old_size = n.size;
    if len == old_size {
        n.mtime = now_unix();
        return Ok(());
    }
    if len < old_size {
        let keep_pages = len.div_ceil(PAGE_SIZE) as usize;
        let mut total = total_pages();
        for i in keep_pages..MAX_PAGES {
            let p = n.pages[i];
            if p != 0 {
                free_frame(u64::from(p));
                n.pages[i] = 0;
                total = total.saturating_sub(1);
            }
        }
        n.size = len;
        if keep_pages > 0 {
            let off = (len % PAGE_SIZE) as usize;
            if off != 0 {
                let phys = n.pages[keep_pages - 1];
                if phys != 0 {
                    // SAFETY: a retained page of this file, inside the physmap.
                    unsafe {
                        core::ptr::write_bytes(
                            (PHYSMAP_BASE + u64::from(phys) + off as u64) as *mut u8,
                            0,
                            PAGE_SIZE as usize - off,
                        );
                    }
                }
            }
        }
        n.mtime = now_unix();
        set_total_pages(total);
        return Ok(());
    }
    let new_pages = len.div_ceil(PAGE_SIZE) as usize;
    let old_pages = n.pages;
    let mut missing = 0usize;
    for i in 0..new_pages {
        if old_pages[i] == 0 {
            missing += 1;
        }
    }
    if total_pages() + missing > MAX_TOTAL_PAGES {
        return Err(VfsError::Io);
    }
    let mut total = total_pages();
    let mut failed = false;
    for i in 0..new_pages {
        if n.pages[i] == 0 {
            let Some(phys) = alloc_frame() else {
                failed = true;
                break;
            };
            let Ok(frame) = u32::try_from(phys) else {
                free_frame(phys);
                failed = true;
                break;
            };
            // SAFETY: a fresh frame, zeroed through the physmap.
            unsafe {
                core::ptr::write_bytes((PHYSMAP_BASE + phys) as *mut u8, 0, PAGE_SIZE as usize);
            }
            n.pages[i] = frame;
            total += 1;
        }
    }
    if failed {
        for i in 0..new_pages {
            if old_pages[i] == 0 && n.pages[i] != 0 {
                free_frame(u64::from(n.pages[i]));
                n.pages[i] = 0;
            }
        }
        return Err(VfsError::Io);
    }
    // New pages are already zero; also clear any stale bytes in existing
    // pages between the old size and the new size (an earlier shrink may
    // have left bytes beyond its size in the retained page).
    zero_file_bytes(n, old_size, len);
    n.size = len;
    n.mtime = now_unix();
    set_total_pages(total);
    Ok(())
}

/// `SYS_TRUNCATE` for a tmpfs path (regular files only; 256 KiB cap).
pub fn truncate(path: &str, len: u64) -> Result<(), VfsError> {
    let i = resolve(path).ok_or(VfsError::NotFound)?;
    truncate_node(i, len)
}

/// `SYS_FTRUNCATE` for an open tmpfs handle.
pub fn truncate_handle(h: &Handle, len: u64) -> Result<(), VfsError> {
    truncate_node(h.ino as usize, len)
}

/// Size, kind and modify time of an open tmpfs handle (a live inode; an
/// unlinked file still reports its size/mtime until the last close).
pub fn statx_handle(h: &Handle) -> Option<(u64, bool, u64)> {
    let n = &nodes()[h.ino as usize];
    match n.kind {
        Kind::File => Some((n.size, false, n.mtime)),
        _ => None,
    }
}

/// Release one open handle; the last close of an unlinked file frees its
/// pages and inode (the invariant-12 drop hook).
pub fn close(h: &mut Handle) -> Result<(), VfsError> {
    let idx = h.ino as usize;
    let n = &mut nodes()[idx];
    if n.kind == Kind::Free {
        return Ok(());
    }
    n.opens = n.opens.saturating_sub(1);
    if n.opens == 0 && n.unlinked {
        free_node_slot(idx);
    }
    Ok(())
}

pub fn unlink(path: &str) -> Result<(), VfsError> {
    let i = resolve(path).ok_or(VfsError::NotFound)?;
    let n = &mut nodes()[i];
    if n.kind == Kind::Dir {
        return Err(VfsError::IsDir);
    }
    if n.opens > 0 {
        n.unlinked = true;
    } else {
        free_node_slot(i);
    }
    Ok(())
}

/// Rename a file within tmpfs. Plain rename refuses an existing target;
/// `replace` overwrites it (both files must be closed). Directories are
/// refused. This is an in-memory inode move, so the editor's temp+rename save
/// also works under `/tmp`.
pub fn rename(src: &str, dst: &str, replace: bool) -> Result<(), VfsError> {
    let si = resolve(src).ok_or(VfsError::NotFound)?;
    if nodes()[si].kind != Kind::File {
        return Err(VfsError::Io);
    }
    let (dparent, dname) = parent_and_name(dst).ok_or(VfsError::NotFound)?;
    if !valid_name(dname.as_bytes()) {
        return Err(VfsError::Io);
    }
    let ddir = resolve_dir(dparent).ok_or(VfsError::NotFound)?;
    let di = find_child(ddir, dname.as_bytes());
    if di == Some(si) {
        return Ok(());
    }
    if let Some(di) = di {
        if !replace || nodes()[di].kind != Kind::File {
            return Err(VfsError::Io);
        }
        if nodes()[si].opens > 0 || nodes()[di].opens > 0 {
            return Err(VfsError::Io);
        }
        free_pages(di);
        let mut moved = nodes()[si];
        moved.parent = ddir as u8;
        moved.name = [0; NAME_MAX];
        moved.name[..dname.len()].copy_from_slice(dname.as_bytes());
        moved.name_len = dname.len() as u8;
        moved.opens = 0;
        moved.unlinked = false;
        nodes()[di] = moved;
        nodes()[si] = EMPTY;
    } else {
        let n = &mut nodes()[si];
        n.parent = ddir as u8;
        n.name = [0; NAME_MAX];
        n.name[..dname.len()].copy_from_slice(dname.as_bytes());
        n.name_len = dname.len() as u8;
    }
    Ok(())
}

pub fn mkdir(path: &str) -> Result<(), VfsError> {
    let (parent, name) = parent_and_name(path).ok_or(VfsError::NotFound)?;
    if !valid_name(name.as_bytes()) {
        return Err(VfsError::Io);
    }
    let dir = resolve_dir(parent).ok_or(VfsError::NotFound)?;
    if find_child(dir, name.as_bytes()).is_some() {
        return Err(VfsError::Io);
    }
    let idx = nodes()
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, n)| n.kind == Kind::Free)
        .map(|(i, _)| i)
        .ok_or(VfsError::Io)?;
    let n = &mut nodes()[idx];
    *n = EMPTY;
    n.kind = Kind::Dir;
    n.parent = dir as u8;
    n.name[..name.len()].copy_from_slice(name.as_bytes());
    n.name_len = name.len() as u8;
    Ok(())
}

pub fn rmdir(path: &str) -> Result<(), VfsError> {
    let i = resolve(path).ok_or(VfsError::NotFound)?;
    let n = &nodes()[i];
    if n.kind != Kind::Dir {
        return Err(VfsError::Io);
    }
    if i == ROOT {
        return Err(VfsError::MountPoint);
    }
    let ns = nodes();
    if ns
        .iter()
        .skip(1)
        .any(|c| c.kind != Kind::Free && !c.unlinked && c.parent as usize == i)
    {
        return Err(VfsError::Io);
    }
    free_node_slot(i);
    Ok(())
}
