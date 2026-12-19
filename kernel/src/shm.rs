//! Named shared-memory objects (P10).
//!
//! All state is a fixed static table (no heap): up to `MAX_SHM_OBJECTS`
//! objects, each holding one base frame reference per page (allocated from the
//! frame allocator and zeroed on creation), a 1..=31-byte name and a count of
//! open handles. Each `Process` owns a small table of `MAX_SHM_HANDLES` open
//! handles; a handle's value is `object index + 1` (0 = free) and `shm_open`
//! returns the handle slot index. Handle opens take an object reference; the
//! last `shm_close` (or exec/exit release) removes the name and drops the
//! object's base frame references. Mappings hold share references
//! (`frames::share`), so they stay valid after the object is destroyed until
//! unmapped or the address space is destroyed.
//!
//! All accesses hold the BKL; frame operations are lock-free, so close/exec/
//! exit paths never allocate. `frames::release` is used for the base owner
//! because mapped frames carry extra share references.

use common::{PAGE_SIZE, PHYSMAP_BASE, SHM_CREATE};

/// Static object slots.
pub const MAX_SHM_OBJECTS: usize = 8;
/// Per-process open-handle slots (`0..MAX_SHM_HANDLES` is the handle id).
pub const MAX_SHM_HANDLES: usize = 4;
/// Largest object: 256 pages = 1 MiB (large enough for the P11 640x400
/// surfaces, 1,024,000 bytes = 250 pages).
pub const SHM_MAX_PAGES: usize = 256;
/// Longest object name in bytes (without the NUL terminator).
pub const SHM_NAME_MAX: usize = 31;

struct ShmObj {
    used: bool,
    name_len: u8,
    name: [u8; SHM_NAME_MAX + 1],
    pages: u16,
    frames: [u32; SHM_MAX_PAGES],
    refs: u16,
}

impl ShmObj {
    const fn new() -> Self {
        ShmObj {
            used: false,
            name_len: 0,
            name: [0; SHM_NAME_MAX + 1],
            pages: 0,
            frames: [0u32; SHM_MAX_PAGES],
            refs: 0,
        }
    }
}

static mut SHM: [ShmObj; MAX_SHM_OBJECTS] = [const { ShmObj::new() }; MAX_SHM_OBJECTS];

#[allow(clippy::deref_addrof)] // static-mut accessor uses &raw, never a plain reference
fn table() -> &'static mut [ShmObj; MAX_SHM_OBJECTS] {
    crate::bkl::assert_held();
    // SAFETY: BKL held; callers keep the reference short and never nest it.
    unsafe { &mut *(&raw mut SHM) }
}

fn drop_object_ref(idx: usize) {
    let t = table();
    let o = &mut t[idx];
    if !o.used {
        return;
    }
    if o.refs > 0 {
        o.refs -= 1;
    }
    if o.refs == 0 {
        // Release the base owner of every page (mapped pages still carry their
        // own share references).
        let pages = o.pages as usize;
        for i in 0..pages {
            crate::frames::release(u64::from(o.frames[i]));
        }
        *o = ShmObj::new();
    }
}

/// `shm_open`: create or open an object and put its handle in the first free
/// slot of `handles`. Returns the handle slot index (the syscall's id), or
/// `None` on any failure (nothing is created or changed).
pub fn open(
    name: &[u8],
    size: u64,
    flags: u64,
    handles: &mut [u8; MAX_SHM_HANDLES],
) -> Option<u64> {
    if name.is_empty() || name.len() > SHM_NAME_MAX || flags & !SHM_CREATE != 0 {
        return None;
    }
    let hslot = handles.iter().position(|&h| h == 0)?;
    let t = table();
    if flags & SHM_CREATE != 0 {
        if size == 0 {
            return None;
        }
        let bytes = size.checked_add(PAGE_SIZE - 1)? & !(PAGE_SIZE - 1);
        let pages = (bytes / PAGE_SIZE) as usize;
        if pages == 0 || pages > SHM_MAX_PAGES {
            return None;
        }
        if t.iter()
            .any(|o| o.used && &o.name[..o.name_len as usize] == name)
        {
            return None; // already exists
        }
        let oi = t.iter().position(|o| !o.used)?;
        let mut frames = [0u32; SHM_MAX_PAGES];
        let mut got = 0usize;
        while got < pages {
            let Some(phys) = crate::frames::alloc_frame() else {
                for f in &frames[..got] {
                    crate::frames::free_frame(u64::from(*f));
                }
                return None;
            };
            let Ok(frame) = u32::try_from(phys) else {
                crate::frames::free_frame(phys);
                for f in &frames[..got] {
                    crate::frames::free_frame(u64::from(*f));
                }
                return None;
            };
            // SAFETY: freshly allocated frame inside the physmap window.
            unsafe {
                ((PHYSMAP_BASE + phys) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
            }
            frames[got] = frame;
            got += 1;
        }
        let o = &mut t[oi];
        o.used = true;
        o.name_len = name.len() as u8;
        o.name[..name.len()].copy_from_slice(name);
        o.pages = pages as u16;
        o.frames = frames;
        o.refs = 1;
        handles[hslot] = (oi + 1) as u8;
        Some(hslot as u64)
    } else {
        if size != 0 {
            return None;
        }
        let oi = t
            .iter()
            .position(|o| o.used && &o.name[..o.name_len as usize] == name)?;
        let o = &mut t[oi];
        o.refs = o.refs.checked_add(1)?;
        handles[hslot] = (oi + 1) as u8;
        Some(hslot as u64)
    }
}

/// `shm_close`: drop handle `id` of the caller. Returns false when the handle
/// is not open.
pub fn close(handles: &mut [u8; MAX_SHM_HANDLES], id: u64) -> bool {
    let slot = id as usize;
    if id as usize >= MAX_SHM_HANDLES || handles[slot] == 0 {
        return false;
    }
    let v = handles[slot];
    handles[slot] = 0;
    let oi = (v - 1) as usize;
    if oi >= MAX_SHM_OBJECTS {
        return false;
    }
    drop_object_ref(oi);
    true
}

/// Resolve handle `id` to its object index when the handle is open.
pub fn object_of(handles: &[u8; MAX_SHM_HANDLES], id: u64) -> Option<usize> {
    let slot = id as usize;
    if slot >= MAX_SHM_HANDLES {
        return None;
    }
    let v = handles[slot];
    if v == 0 || v as usize > MAX_SHM_OBJECTS {
        return None;
    }
    let oi = (v - 1) as usize;
    if table()[oi].used {
        Some(oi)
    } else {
        None
    }
}

/// Page count of a live object.
pub fn pages(idx: usize) -> Option<usize> {
    let o = table().get(idx)?;
    (o.used && o.pages > 0).then_some(o.pages as usize)
}

/// Physical base frame of one page of a live object.
pub fn frame(idx: usize, page: usize) -> Option<u64> {
    let o = table().get(idx)?;
    if !o.used || page >= o.pages as usize {
        return None;
    }
    Some(u64::from(o.frames[page]))
}

/// Add one open reference for every handle in `handles` (fork copies the
/// parent's handle table).
pub fn retain_handles(handles: &[u8; MAX_SHM_HANDLES]) {
    let t = table();
    for &v in handles {
        if v != 0 && (v as usize) <= MAX_SHM_OBJECTS {
            let o = &mut t[(v - 1) as usize];
            if o.used {
                o.refs = o.refs.saturating_add(1);
            }
        }
    }
}

/// Drop every handle in `handles` (exec, exit, slot teardown).
pub fn release_handles(handles: &mut [u8; MAX_SHM_HANDLES]) {
    for slot in 0..MAX_SHM_HANDLES {
        let v = handles[slot];
        if v != 0 {
            handles[slot] = 0;
            let oi = (v - 1) as usize;
            if oi < MAX_SHM_OBJECTS {
                drop_object_ref(oi);
            }
        }
    }
}
