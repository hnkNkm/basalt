//! Minimal service supervisor (Wave 2).
//!
//! Reads up to 8 services from the fixed root config `/SERVICES.TXT`
//! (`NAME=CMD [ARGS...]`, blank/`#` lines ignored; max 6 argv tokens, each
//! NUL-terminated token at most 63 bytes). A missing or empty config falls
//! back to the built-in default `NETD=/netd.elf daemon`. Valid entries past
//! the 8-service table limit are ignored with one
//! `supervisor: too many services (max 8)` line (the first 8 still start).
//!
//! Behaviour:
//! - Spawn every configured service (absolute command or root-relative: a
//!   token without a leading `/` is resolved from `/`).
//! - Monitor children with `SYS_WAIT_ANY` (child, 100 ms timeout) +
//!   `wait(WNOHANG)`; when a service exits, log
//!   `supervisor: restart <name> (status <N>)` and respawn it after a bounded
//!   backoff (1 s, then 2 s; reset after the child ran for 10 s). Startup logs
//!   `supervisor: start <name>`.
//! - On SIGTERM/SIGINT: stop respawning, SIGTERM every live child, wait up to
//!   2 s reaping them, SIGKILL the rest, log `supervisor: exit` and exit 0.
//!
//! Fixed tables only: no heap allocation and no extra kernel state. Children
//! inherit the supervisor's process group and descriptors 0/1/2.
#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use core::sync::atomic::{AtomicBool, Ordering};
use ulib::{
    close, exit, kill, open_cstr, puts, read, sigaction, spawn_flags, uptime_ms, wait_any,
    wait_flags, Line, WaitSpec, O_RDONLY, SIGINT, SIGKILL, SIGTERM, WAIT_ANY_CHILD, WNOHANG,
};

const MAX_SERVICES: usize = 8;
const MAX_ARGS: usize = 6;
const ARG_BYTES: usize = 64;
const NAME_BYTES: usize = 16;
const CONFIG_BYTES: usize = 512;
const TICK_MS: u64 = 100;
const BACKOFF_MIN_MS: u64 = 1000;
const BACKOFF_MAX_MS: u64 = 2000;
const RUN_RESET_MS: u64 = 10_000;
const KILL_GRACE_MS: u64 = 2000;

#[derive(Clone, Copy)]
struct Service {
    used: bool,
    name: [u8; NAME_BYTES],
    name_len: usize,
    argv: [[u8; ARG_BYTES]; MAX_ARGS],
    argc: usize,
    pid: u64,
    restarts: u32,
    next_start_ms: u64,
    started_ms: u64,
}

const EMPTY_SERVICE: Service = Service {
    used: false,
    name: [0; NAME_BYTES],
    name_len: 0,
    argv: [[0; ARG_BYTES]; MAX_ARGS],
    argc: 0,
    pid: 0,
    restarts: 0,
    next_start_ms: 0,
    started_ms: 0,
};

static mut SERVICES: [Service; MAX_SERVICES] = [EMPTY_SERVICE; MAX_SERVICES];
static STOP: AtomicBool = AtomicBool::new(false);

fn stop_requested() -> bool {
    STOP.load(Ordering::Relaxed)
}

extern "C" fn on_stop(_sig: u64) {
    STOP.store(true, Ordering::SeqCst);
}

#[allow(clippy::deref_addrof)]
fn services() -> &'static mut [Service; MAX_SERVICES] {
    // SAFETY: single-threaded supervisor; the signal handler only sets STOP.
    unsafe { &mut *(&raw mut SERVICES) }
}

fn log_name(prefix: &str, name: &[u8]) -> Line {
    let mut line = Line::new();
    line.str(prefix).bytes(name);
    line
}

fn arg_copy(dst: &mut [u8; ARG_BYTES], src: &[u8]) -> bool {
    if src.len() >= ARG_BYTES {
        return false;
    }
    dst[..src.len()].copy_from_slice(src);
    dst[src.len()] = 0;
    true
}

fn parse_services(buf: &[u8]) -> (usize, bool) {
    let table = services();
    let mut count = 0usize;
    let mut overflow = false;
    let mut start = 0usize;
    while start < buf.len() {
        let mut end = start;
        while end < buf.len() && buf[end] != b'\n' {
            end += 1;
        }
        let mut line = &buf[start..end];
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        start = end + 1;
        let mut p = 0usize;
        while p < line.len() && (line[p] == b' ' || line[p] == b'\t') {
            p += 1;
        }
        if p >= line.len() || line[p] == b'#' {
            continue;
        }
        let Some(eq) = line[p..].iter().position(|&c| c == b'=') else {
            continue;
        };
        let eq = p + eq;
        let mut ne = eq;
        while ne > p && (line[ne - 1] == b' ' || line[ne - 1] == b'\t') {
            ne -= 1;
        }
        let name = &line[p..ne];
        if name.is_empty() || name.len() > NAME_BYTES - 1 {
            continue;
        }
        let mut svc = EMPTY_SERVICE;
        svc.name[..name.len()].copy_from_slice(name);
        svc.name_len = name.len();
        let mut i = eq + 1;
        let mut ok = true;
        while i < line.len() && svc.argc < MAX_ARGS {
            while i < line.len() && (line[i] == b' ' || line[i] == b'\t') {
                i += 1;
            }
            if i >= line.len() {
                break;
            }
            let ts = i;
            while i < line.len() && line[i] != b' ' && line[i] != b'\t' {
                i += 1;
            }
            let tok = &line[ts..i];
            let slot = &mut svc.argv[svc.argc];
            if svc.argc == 0 && tok.first() != Some(&b'/') {
                if !arg_copy(slot, tok) {
                    ok = false;
                    break;
                }
                // arg_copy wrote at slot[0..]; shift right by one for the '/'.
                let mut k = tok.len();
                while k > 0 {
                    slot[k] = slot[k - 1];
                    k -= 1;
                }
                slot[0] = b'/';
            } else if !arg_copy(slot, tok) {
                ok = false;
                break;
            }
            svc.argc += 1;
        }
        if ok && svc.argc > 0 {
            svc.used = true;
            if count < MAX_SERVICES {
                table[count] = svc;
                count += 1;
            } else {
                overflow = true;
            }
        }
    }
    (count, overflow)
}

fn parse_and_load() -> (usize, bool) {
    let table = services();
    let mut count = 0usize;
    let mut overflow = false;
    let fd = open_cstr(c"/SERVICES.TXT", O_RDONLY);
    if fd >= 0 {
        let mut buf = [0u8; CONFIG_BYTES];
        let mut len = 0usize;
        loop {
            if len >= buf.len() {
                break;
            }
            let n = read(fd as u64, &mut buf[len..]);
            if n <= 0 {
                break;
            }
            len += n as usize;
        }
        let _ = close(fd as u64);
        (count, overflow) = parse_services(&buf[..len]);
    }
    if count == 0 {
        let svc = &mut table[0];
        *svc = EMPTY_SERVICE;
        svc.name[..4].copy_from_slice(b"NETD");
        svc.name_len = 4;
        let _ = arg_copy(&mut svc.argv[0], b"/netd.elf");
        let _ = arg_copy(&mut svc.argv[1], b"daemon");
        svc.argc = 2;
        svc.used = true;
        count = 1;
    }
    (count, overflow)
}

fn spawn_service(svc: &mut Service) -> bool {
    if svc.argc == 0 {
        return false;
    }
    let mut refs: [&CStr; MAX_ARGS] = [c""; MAX_ARGS];
    let mut i = 0usize;
    while i < svc.argc {
        // SAFETY: parse_services NUL-terminated every stored token.
        refs[i] = unsafe { CStr::from_bytes_with_nul_unchecked(&svc.argv[i]) };
        i += 1;
    }
    let path = refs[0];
    let pid = spawn_flags(path, &refs[..svc.argc], 0);
    let now = uptime_ms();
    if pid > 0 {
        svc.pid = pid as u64;
        svc.started_ms = now;
        log_name("supervisor: start ", &svc.name[..svc.name_len])
            .str("\n")
            .flush();
        true
    } else {
        log_name("supervisor: spawn error ", &svc.name[..svc.name_len])
            .str("\n")
            .flush();
        svc.pid = 0;
        svc.restarts = svc.restarts.saturating_add(1);
        let backoff = if svc.restarts <= 1 {
            BACKOFF_MIN_MS
        } else {
            BACKOFF_MAX_MS
        };
        svc.next_start_ms = now.saturating_add(backoff);
        false
    }
}

fn find_service(pid: u64) -> Option<usize> {
    if pid == 0 {
        return None;
    }
    let table = services();
    table.iter().position(|s| s.used && s.pid == pid)
}

/// Reap every exited child. During normal operation a reaped service is
/// logged and scheduled for restart; during shutdown (`restart == false`)
/// only its pid is cleared.
fn reap_children(restart: bool) {
    loop {
        let mut status = 0u64;
        let pid = wait_flags(0, Some(&mut status), WNOHANG);
        if pid <= 0 {
            break;
        }
        let pid = pid as u64;
        let Some(idx) = find_service(pid) else {
            continue;
        };
        let table = services();
        let svc = &mut table[idx];
        svc.pid = 0;
        if restart {
            let now = uptime_ms();
            let ran = now.saturating_sub(svc.started_ms);
            if ran >= RUN_RESET_MS {
                svc.restarts = 0;
            }
            svc.restarts = svc.restarts.saturating_add(1);
            let backoff = if svc.restarts <= 1 {
                BACKOFF_MIN_MS
            } else {
                BACKOFF_MAX_MS
            };
            svc.next_start_ms = now.saturating_add(backoff);
            let mut line = log_name("supervisor: restart ", &svc.name[..svc.name_len]);
            line.str(" (status ").num(status).str(")\n").flush();
        }
    }
}

fn shutdown() -> ! {
    let table = services();
    let mut i = 0usize;
    while i < MAX_SERVICES {
        if table[i].used && table[i].pid != 0 {
            let _ = kill(table[i].pid, SIGTERM);
        }
        i += 1;
    }
    let deadline = uptime_ms().saturating_add(KILL_GRACE_MS);
    loop {
        reap_children(false);
        let mut alive = false;
        let mut j = 0usize;
        while j < MAX_SERVICES {
            if table[j].used && table[j].pid != 0 {
                alive = true;
            }
            j += 1;
        }
        if !alive || uptime_ms() >= deadline {
            break;
        }
        let _ = ulib::sleep_ms(20);
    }
    let mut i = 0usize;
    while i < MAX_SERVICES {
        if table[i].used && table[i].pid != 0 {
            let _ = kill(table[i].pid, SIGKILL);
        }
        i += 1;
    }
    let mut i = 0usize;
    while i < MAX_SERVICES {
        if table[i].used && table[i].pid != 0 {
            let pid = table[i].pid;
            let _ = wait_flags(pid, None, 0);
            table[i].pid = 0;
        }
        i += 1;
    }
    puts("supervisor: exit\n");
    exit(0)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(_argc: usize, _argv: *const *const c_char) -> ! {
    let _ = sigaction(SIGTERM, on_stop);
    let _ = sigaction(SIGINT, on_stop);
    let (count, overflow) = parse_and_load();
    if overflow {
        Line::new()
            .str("supervisor: too many services (max ")
            .num(MAX_SERVICES as u64)
            .str(")\n")
            .flush();
    }
    let table = services();
    let mut i = 0usize;
    while i < count {
        let _ = spawn_service(&mut table[i]);
        i += 1;
    }
    let spec = [WaitSpec {
        kind: WAIT_ANY_CHILD,
        id: 0,
    }];
    while !stop_requested() {
        // Wait for a child event or a short timeout so the backoff and
        // shutdown flag are checked without busy spinning.
        let _ = wait_any(&spec, TICK_MS);
        reap_children(true);
        if stop_requested() {
            break;
        }
        let now = uptime_ms();
        let mut i = 0usize;
        while i < count {
            let svc = &mut services()[i];
            if svc.used && svc.pid == 0 && now >= svc.next_start_ms {
                let _ = spawn_service(svc);
            }
            i += 1;
        }
    }
    shutdown()
}
