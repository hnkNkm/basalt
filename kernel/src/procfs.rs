//! `/proc`: read-only generated files, snapshotted at open.
//!
//! `meminfo` and `uptime` use the kernel's own numbers; `ps` lists every live
//! process and `<pid>` is one status line; `dmesg` copies the 16 KiB kernel
//! log ring. Non-dmesg content is generated into a bounded 1024-byte heap
//! buffer (`try_reserve_exact` fails the open instead of panicking) owned by
//! the VFS handle; dmesg allocates exactly the current ring length (at most
//! 16384 bytes). Reads copy from the snapshot and never regenerate. Listings
//! add the live pids to the four fixed names.

use crate::process::{proc_info, proc_snapshot, try_current_pid, ProcInfo, MAX_PROCS};
use crate::vfs::VfsError;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use kcore::path::{comm_str, COMM_MAX};

/// Enough for 16 `ps` lines with 15-byte process names plus slack.
pub const BUF_CAP: usize = 1536;

pub struct Snapshot {
    buf: Vec<u8>,
}

impl Snapshot {
    pub fn size(&self) -> u64 {
        self.buf.len() as u64
    }

    pub fn read(&self, off: u64, dst: &mut [u8]) -> usize {
        let start = core::cmp::min(off, self.buf.len() as u64) as usize;
        let n = core::cmp::min(dst.len(), self.buf.len() - start);
        dst[..n].copy_from_slice(&self.buf[start..start + n]);
        n
    }
}

/// A bounded writer: appends until `BUF_CAP`; all generated content fits.
struct Out {
    buf: Vec<u8>,
}

impl Out {
    fn new() -> Result<Out, VfsError> {
        let mut buf = Vec::new();
        buf.try_reserve_exact(BUF_CAP).map_err(|_| VfsError::Io)?;
        Ok(Out { buf })
    }
    fn push(&mut self, s: &str) {
        let room = BUF_CAP.saturating_sub(self.buf.len());
        let n = core::cmp::min(room, s.len());
        self.buf.extend_from_slice(&s.as_bytes()[..n]);
    }
}

impl Write for Out {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.push(s);
        Ok(())
    }
}

fn state_name(state: u8) -> &'static str {
    match state {
        0 => "R",
        1 => "B",
        _ => "S",
    }
}

fn cpu_num(cpu: u8) -> Option<u8> {
    (cpu != 0xff).then_some(cpu)
}

fn ps(out: &mut Out) {
    let mut infos = [ProcInfo {
        pid: 0,
        ppid: 0,
        pgid: 0,
        comm: [0; COMM_MAX],
        state: 0,
        cpu: 0xff,
    }; MAX_PROCS];
    let n = proc_snapshot(&mut infos);
    for info in &infos[..n] {
        let name = comm_str(&info.comm);
        let _ = match cpu_num(info.cpu) {
            Some(cpu) => writeln!(
                out,
                "pid {} ppid {} pgid {} state {} cpu {} name {}",
                info.pid,
                info.ppid,
                info.pgid,
                state_name(info.state),
                cpu,
                name
            ),
            None => writeln!(
                out,
                "pid {} ppid {} pgid {} state {} cpu - name {}",
                info.pid,
                info.ppid,
                info.pgid,
                state_name(info.state),
                name
            ),
        };
    }
}

fn status(out: &mut Out, info: &ProcInfo) {
    let name = comm_str(&info.comm);
    let _ = match cpu_num(info.cpu) {
        Some(cpu) => writeln!(
            out,
            "pid {} ppid {} pgid {} state {} cpu {} name {}",
            info.pid,
            info.ppid,
            info.pgid,
            state_name(info.state),
            cpu,
            name
        ),
        None => writeln!(
            out,
            "pid {} ppid {} pgid {} state {} cpu - name {}",
            info.pid,
            info.ppid,
            info.pgid,
            state_name(info.state),
            name
        ),
    };
}

/// The fixed names (including `self`) followed by live pids in ascending
/// order.
pub fn list() -> Vec<(String, u32, bool)> {
    let mut out: Vec<(String, u32, bool)> = ["meminfo", "uptime", "ps", "dmesg", "version", "self"]
        .iter()
        .map(|name| (String::from(*name), 0, false))
        .collect();
    let mut infos = [ProcInfo {
        pid: 0,
        ppid: 0,
        pgid: 0,
        comm: [0; COMM_MAX],
        state: 0,
        cpu: 0xff,
    }; MAX_PROCS];
    let n = proc_snapshot(&mut infos);
    let mut pids = [0u64; MAX_PROCS];
    for (i, info) in infos[..n].iter().enumerate() {
        pids[i] = info.pid;
    }
    let pids = &mut pids[..n];
    let mut i = 1;
    while i < pids.len() {
        let mut j = i;
        while j > 0 && pids[j - 1] > pids[j] {
            pids.swap(j - 1, j);
            j -= 1;
        }
        i += 1;
    }
    let mut buf = [0u8; 20];
    for pid in pids.iter() {
        let mut v = *pid;
        let mut k = buf.len();
        loop {
            k -= 1;
            buf[k] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        let name = core::str::from_utf8(&buf[k..]).expect("procfs: pid digits");
        out.push((String::from(name), 0, false));
    }
    out
}

pub fn lookup(name: &str) -> Option<(u64, bool)> {
    match name {
        "meminfo" | "uptime" | "ps" | "dmesg" | "version" => Some((0, false)),
        "self" => {
            let pid = try_current_pid()?;
            proc_info(pid)?;
            Some((0, false))
        }
        _ => {
            let pid = name.parse::<u64>().ok()?;
            proc_info(pid)?;
            Some((0, false))
        }
    }
}

/// Generate the file content into its bounded snapshot buffer.
pub fn open(name: &str) -> Result<Snapshot, VfsError> {
    if name == "dmesg" {
        let buf = crate::klog::snapshot().ok_or(VfsError::Io)?;
        return Ok(Snapshot { buf });
    }
    let mut out = Out::new()?;
    match name {
        "meminfo" => {
            let (free, used, total) = crate::frames::stats();
            let (hused, hfree) = crate::heap::stats();
            let _ = writeln!(
                out,
                "frames: total {} ({} MiB), free {}, used {}\nheap:   used {} B, free {} B",
                total,
                total / 256,
                free,
                used,
                hused,
                hfree
            );
        }
        "uptime" => {
            let (s, cs) = crate::timer::uptime_secs();
            let _ = writeln!(out, "up {}.{:02} s", s, cs);
        }
        "version" => {
            let _ = write!(out, "{}", crate::shell::VERSION);
        }
        "ps" => ps(&mut out),
        "self" => {
            let pid = try_current_pid().ok_or(VfsError::NotFound)?;
            let info = proc_info(pid).ok_or(VfsError::NotFound)?;
            status(&mut out, &info);
        }
        _ => {
            let pid = name.parse::<u64>().map_err(|_| VfsError::NotFound)?;
            let info = proc_info(pid).ok_or(VfsError::NotFound)?;
            status(&mut out, &info);
        }
    }
    Ok(Snapshot { buf: out.buf })
}
