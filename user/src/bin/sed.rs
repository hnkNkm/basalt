//! `sed [-n] [-E] [-i] [-e SCRIPT]... [SCRIPT] [file...]`: stream editor.
//!
//! Supported commands (one script or multiple `-e` joined by newlines):
//! `s/PAT/REP/[g]` (any delimiter; BRE by default, ERE with `-E`; `&` is the
//! whole match and `\1`..`\9` are capture groups; `g` replaces all
//! non-overlapping matches), `d` (delete), `p` (print), `q` (quit), with
//! optional single addresses `N` (line number), `$` (last line) and
//! `/PAT/` (regex). Lines not deleted are printed by default; `-n` suppresses
//! that. `-i` rewrites each named file in place atomically (temp file +
//! sync + rename via `ulib::AtomicFile`); stdin cannot be edited in place.
//! No ranges, `!`, append/insert/change, labels or `;&`/`;;&`.
//!
//! Bounded buffers: script 1 KiB (max 24 commands), each input line 16 KiB
//! (`sed: <name>: line too long`), substituted pattern space 16 KiB. Regex
//! limits are the shared engine's (256 B pattern, 9 groups; byte/ASCII
//! classes, UTF-8 scalar `.`). Missing files print `sed: <f>: not found` /
//! `is a directory` and exit 1; bad usage or script errors exit 2; regex/IO
//! errors exit 1 (with `sed: ...` on stderr). Output preserves whether the
//! final input line had a newline.

#![no_std]
#![no_main]

#[path = "../regex.rs"]
mod regex;

use core::ffi::{c_char, CStr};
use regex::{compile, Regex};
use ulib::alloc::vec::Vec;
use ulib::atomic::AtomicFile;
use ulib::{
    arg, close, exit, open_cstr, read, stat, utf8_unit_len, write_all, Stat, KIND_DIR, O_RDONLY,
    STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO,
};

const SCRIPT_MAX: usize = 1024;
const MAX_CMDS: usize = 24;
const MAX_FILES: usize = 16;
const LINE_MAX: usize = 16384;
const OUT_MAX: usize = LINE_MAX;
const MAX_GROUPS: usize = 9;

fn error(name: &[u8], msg: &str) {
    write_all(STDERR_FILENO, b"sed: ");
    write_all(STDERR_FILENO, name);
    write_all(STDERR_FILENO, msg.as_bytes());
}

fn usage() -> ! {
    write_all(
        STDERR_FILENO,
        b"usage: sed [-n] [-E] [-i] [-e SCRIPT]... [SCRIPT] [file...]\n",
    );
    exit(2)
}

enum Addr {
    Line(u64),
    Last,
    Pattern(Regex),
}

enum Kind {
    Sub {
        re: Regex,
        repl: Vec<u8>,
        global: bool,
    },
    Delete,
    Print,
    Quit,
}

struct Cmd {
    addr: Option<Addr>,
    kind: Kind,
}

fn parse_delimited(src: &[u8], pos: &mut usize, delim: u8) -> Result<Vec<u8>, &'static str> {
    let mut out = Vec::new();
    while *pos < src.len() {
        let b = src[*pos];
        if b == b'\\' && *pos + 1 < src.len() {
            let nx = src[*pos + 1];
            if nx == delim {
                out.push(delim);
                *pos += 2;
            } else if nx == b'\n' {
                out.push(b'\\');
                out.push(b'\n');
                *pos += 2;
            } else {
                out.push(b'\\');
                out.push(nx);
                *pos += 2;
            }
        } else if b == delim {
            *pos += 1;
            return Ok(out);
        } else if b == b'\n' {
            return Err("missing delimiter");
        } else {
            out.push(b);
            *pos += 1;
        }
    }
    Err("missing delimiter")
}

fn parse_script(src: &[u8], extended: bool) -> Result<Vec<Cmd>, &'static str> {
    let mut cmds: Vec<Cmd> = Vec::new();
    let mut i = 0usize;
    loop {
        while i < src.len() && matches!(src[i], b' ' | b'\t' | b'\r' | b'\n' | b';') {
            i += 1;
        }
        if i >= src.len() {
            break;
        }
        if src[i] == b'#' {
            while i < src.len() && src[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if cmds.len() >= MAX_CMDS {
            return Err("too many commands");
        }
        let addr = if src[i] == b'$' {
            i += 1;
            Some(Addr::Last)
        } else if src[i].is_ascii_digit() {
            let start = i;
            let mut v = 0u64;
            while i < src.len() && src[i].is_ascii_digit() {
                v = v
                    .checked_mul(10)
                    .and_then(|x| x.checked_add((src[i] - b'0') as u64))
                    .ok_or("bad line number")?;
                i += 1;
            }
            if i == start {
                return Err("bad line number");
            }
            Some(Addr::Line(v))
        } else if src[i] == b'/' {
            i += 1;
            let pat = parse_delimited(src, &mut i, b'/')?;
            let re = compile(&pat, extended, false).map_err(|e| e.msg())?;
            Some(Addr::Pattern(re))
        } else {
            None
        };
        while i < src.len() && (src[i] == b' ' || src[i] == b'\t') {
            i += 1;
        }
        if i < src.len() && src[i] == b',' {
            return Err("ranges unsupported");
        }
        if i >= src.len() {
            return Err("missing command");
        }
        let c = src[i];
        i += 1;
        let kind = match c {
            b's' => {
                if i >= src.len() {
                    return Err("missing s delimiter");
                }
                let delim = src[i];
                if delim == b'\\' || delim == b'\n' {
                    return Err("bad s delimiter");
                }
                i += 1;
                let pat = parse_delimited(src, &mut i, delim)?;
                let repl = parse_delimited(src, &mut i, delim)?;
                let mut global = false;
                while i < src.len() && !matches!(src[i], b';' | b'\n' | b' ' | b'\t' | b'\r') {
                    match src[i] {
                        b'g' => {
                            global = true;
                            i += 1;
                        }
                        _ => return Err("bad s flag"),
                    }
                }
                let re = compile(&pat, extended, false).map_err(|e| e.msg())?;
                Kind::Sub { re, repl, global }
            }
            b'd' => Kind::Delete,
            b'p' => Kind::Print,
            b'q' => Kind::Quit,
            _ => return Err("unknown command"),
        };
        cmds.push(Cmd { addr, kind });
    }
    Ok(cmds)
}

struct SedInput<'a> {
    files: [Option<&'a CStr>; MAX_FILES],
    nfiles: usize,
    fidx: usize,
    fd: Option<u64>,
    cur: Option<&'a CStr>,
    buf: [u8; 4096],
    pos: usize,
    len: usize,
    eof: bool,
}

impl<'a> SedInput<'a> {
    fn new(files: &[&'a CStr]) -> SedInput<'a> {
        let mut arr = [None; MAX_FILES];
        let mut n = 0usize;
        for &f in files {
            if n < MAX_FILES {
                arr[n] = Some(f);
                n += 1;
            }
        }
        SedInput {
            files: arr,
            nfiles: n,
            fidx: 0,
            fd: None,
            cur: None,
            buf: [0; 4096],
            pos: 0,
            len: 0,
            eof: false,
        }
    }

    fn ensure_fd(&mut self) -> Result<bool, ()> {
        while self.fd.is_none() {
            if self.fidx >= self.nfiles {
                return Ok(false);
            }
            let Some(f) = self.files[self.fidx] else {
                self.fidx += 1;
                continue;
            };
            self.fidx += 1;
            self.cur = Some(f);
            let name = f.to_bytes();
            if name == b"-" {
                self.fd = Some(STDIN_FILENO);
                return Ok(true);
            }
            let mut st = Stat { size: 0, kind: 0 };
            if stat(f, &mut st) < 0 {
                error(name, ": not found\n");
                return Err(());
            }
            if st.kind == KIND_DIR as u64 {
                error(name, ": is a directory\n");
                return Err(());
            }
            let fd = open_cstr(f, O_RDONLY);
            if fd < 0 {
                error(name, ": cannot open\n");
                return Err(());
            }
            self.fd = Some(fd as u64);
            return Ok(true);
        }
        Ok(true)
    }

    /// Read one logical line (concatenating files); returns (length,
    /// had_newline).
    fn read_line(&mut self, out: &mut [u8; LINE_MAX]) -> Result<Option<(usize, bool)>, ()> {
        if self.eof {
            return Ok(None);
        }
        let mut len = 0usize;
        loop {
            if self.fd.is_none() && !self.ensure_fd()? {
                self.eof = true;
                if len > 0 {
                    return Ok(Some((len, false)));
                }
                return Ok(None);
            }
            if self.pos == self.len {
                let fd = match self.fd {
                    Some(fd) => fd,
                    None => continue,
                };
                let n = read(fd, &mut self.buf);
                if n < 0 {
                    let name = self.cur.map(|c| c.to_bytes()).unwrap_or(b"stdin");
                    error(name, ": read error\n");
                    return Err(());
                }
                if n == 0 {
                    if fd != STDIN_FILENO {
                        close(fd);
                    }
                    self.fd = None;
                    self.pos = 0;
                    self.len = 0;
                    continue;
                }
                self.pos = 0;
                self.len = n as usize;
            }
            let b = self.buf[self.pos];
            self.pos += 1;
            if b == b'\n' {
                return Ok(Some((len, true)));
            }
            if len == LINE_MAX {
                let name = self.cur.map(|c| c.to_bytes()).unwrap_or(b"stdin");
                error(name, ": line too long\n");
                return Err(());
            }
            out[len] = b;
            len += 1;
        }
    }
}

impl<'a> Drop for SedInput<'a> {
    fn drop(&mut self) {
        if let Some(fd) = self.fd {
            if fd != STDIN_FILENO {
                let _ = close(fd);
            }
        }
    }
}

fn addr_matches(addr: &Option<Addr>, line_no: u64, is_last: bool, pat: &[u8]) -> bool {
    match addr {
        None => true,
        Some(Addr::Line(n)) => line_no == *n,
        Some(Addr::Last) => is_last,
        Some(Addr::Pattern(re)) => re.is_match(pat),
    }
}

fn out_push(out: &mut [u8; OUT_MAX], olen: &mut usize, bytes: &[u8]) -> Result<(), ()> {
    if *olen + bytes.len() > OUT_MAX {
        error(b"", "line too long\n");
        return Err(());
    }
    out[*olen..*olen + bytes.len()].copy_from_slice(bytes);
    *olen += bytes.len();
    Ok(())
}

fn expand_repl(
    src: &[u8],
    repl: &[u8],
    m: &regex::Match,
    out: &mut [u8; OUT_MAX],
    olen: &mut usize,
) -> Result<(), ()> {
    let mut i = 0usize;
    while i < repl.len() {
        let b = repl[i];
        if b == b'&' {
            out_push(out, olen, &src[m.start..m.end])?;
            i += 1;
        } else if b == b'\\' && i + 1 < repl.len() {
            let nx = repl[i + 1];
            i += 2;
            match nx {
                b'1'..=b'9' => {
                    let g = (nx - b'0') as usize;
                    if g <= MAX_GROUPS {
                        if let Some((gs, ge)) = m.groups[g] {
                            out_push(out, olen, &src[gs..ge])?;
                        }
                    }
                }
                b'n' => out_push(out, olen, b"\n")?,
                b'&' => out_push(out, olen, b"&")?,
                b'\\' => out_push(out, olen, b"\\")?,
                other => out_push(out, olen, &[other])?,
            }
        } else {
            out_push(out, olen, &[b])?;
            i += 1;
        }
    }
    Ok(())
}

fn apply_sub(
    re: &Regex,
    repl: &[u8],
    global: bool,
    src: &[u8],
    out: &mut [u8; OUT_MAX],
) -> Result<usize, ()> {
    let mut olen = 0usize;
    let mut pos = 0usize;
    loop {
        let m = match re.find(src, pos) {
            Ok(Some(m)) => m,
            Ok(None) => break,
            Err(e) => {
                error(b"", "regex: ");
                write_all(STDERR_FILENO, e.msg().as_bytes());
                write_all(STDERR_FILENO, b"\n");
                return Err(());
            }
        };
        if m.start < pos {
            break;
        }
        out_push(out, &mut olen, &src[pos..m.start])?;
        expand_repl(src, repl, &m, out, &mut olen)?;
        pos = m.end;
        if !global {
            break;
        }
        if m.start == m.end {
            if pos >= src.len() {
                break;
            }
            let step = utf8_unit_len(&src[pos..]).max(1);
            let end = (pos + step).min(src.len());
            out_push(out, &mut olen, &src[pos..end])?;
            pos = end;
        }
    }
    out_push(out, &mut olen, &src[pos..])?;
    Ok(olen)
}

fn write_line(fd: u64, line: &[u8], had_nl: bool) -> Result<(), ()> {
    if !write_all(fd, line) || (had_nl && !write_all(fd, b"\n")) {
        error(b"", "write error\n");
        return Err(());
    }
    Ok(())
}

fn process_stream(
    input: &mut SedInput,
    cmds: &[Cmd],
    out_fd: u64,
    suppress: bool,
) -> Result<(), ()> {
    let mut cur_buf = [0u8; LINE_MAX];
    let mut next_buf = [0u8; LINE_MAX];
    let mut cur_info = match input.read_line(&mut cur_buf)? {
        Some(v) => v,
        None => return Ok(()),
    };
    let mut next_info = input.read_line(&mut next_buf)?;
    let mut pat_buf = [0u8; LINE_MAX];
    let mut out_buf = [0u8; OUT_MAX];
    let mut line_no = 1u64;
    loop {
        let (cur_len, cur_nl) = cur_info;
        let is_last = next_info.is_none();
        pat_buf[..cur_len].copy_from_slice(&cur_buf[..cur_len]);
        let mut plen = cur_len;
        let mut deleted = false;
        let mut quit = false;
        for cmd in cmds {
            if !addr_matches(&cmd.addr, line_no, is_last, &pat_buf[..plen]) {
                continue;
            }
            match &cmd.kind {
                Kind::Sub { re, repl, global } => {
                    let n = apply_sub(re, repl, *global, &pat_buf[..plen], &mut out_buf)?;
                    pat_buf[..n].copy_from_slice(&out_buf[..n]);
                    plen = n;
                }
                Kind::Delete => {
                    deleted = true;
                    break;
                }
                Kind::Print => {
                    write_line(out_fd, &pat_buf[..plen], cur_nl)?;
                }
                Kind::Quit => {
                    if !suppress {
                        write_line(out_fd, &pat_buf[..plen], cur_nl)?;
                    }
                    quit = true;
                    deleted = true;
                    break;
                }
            }
        }
        if !deleted && !suppress {
            write_line(out_fd, &pat_buf[..plen], cur_nl)?;
        }
        if quit || next_info.is_none() {
            return Ok(());
        }
        core::mem::swap(&mut cur_buf, &mut next_buf);
        cur_info = match next_info {
            Some(v) => v,
            None => return Ok(()),
        };
        next_info = input.read_line(&mut next_buf)?;
        line_no += 1;
    }
}

fn collect_script(
    argv: *const *const c_char,
    _argc: usize,
    start: usize,
    buf: &mut [u8; SCRIPT_MAX],
    len: &mut usize,
    first: bool,
) -> Result<(), ()> {
    let a = unsafe { arg(argv, start) }.to_bytes();
    if a.len() > SCRIPT_MAX {
        write_all(STDERR_FILENO, b"sed: script too long\n");
        return Err(());
    }
    if !first {
        if *len >= SCRIPT_MAX {
            write_all(STDERR_FILENO, b"sed: script too long\n");
            return Err(());
        }
        buf[*len] = b'\n';
        *len += 1;
    }
    if *len + a.len() > SCRIPT_MAX {
        write_all(STDERR_FILENO, b"sed: script too long\n");
        return Err(());
    }
    buf[*len..*len + a.len()].copy_from_slice(a);
    *len += a.len();
    Ok(())
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut suppress = false;
    let mut extended = false;
    let mut inplace = false;
    let mut have_e = false;
    let mut script = [0u8; SCRIPT_MAX];
    let mut script_len = 0usize;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        if a == b"--" {
            i += 1;
            break;
        }
        if a.len() > 1 && a[0] == b'-' && a != b"-" {
            if a == b"-e" {
                i += 1;
                if i >= argc {
                    usage();
                }
                if collect_script(argv, argc, i, &mut script, &mut script_len, !have_e).is_err() {
                    exit(2);
                }
                have_e = true;
                i += 1;
                continue;
            }
            if a.starts_with(b"-e") {
                if a.len() - 2 > SCRIPT_MAX {
                    write_all(STDERR_FILENO, b"sed: script too long\n");
                    exit(2);
                }
                if !have_e {
                    script_len = 0;
                } else if script_len < SCRIPT_MAX {
                    script[script_len] = b'\n';
                    script_len += 1;
                } else {
                    write_all(STDERR_FILENO, b"sed: script too long\n");
                    exit(2);
                }
                let part = &a[2..];
                if script_len + part.len() > SCRIPT_MAX {
                    write_all(STDERR_FILENO, b"sed: script too long\n");
                    exit(2);
                }
                script[script_len..script_len + part.len()].copy_from_slice(part);
                script_len += part.len();
                have_e = true;
                i += 1;
                continue;
            }
            let mut k = 1usize;
            while k < a.len() {
                match a[k] {
                    b'n' => suppress = true,
                    b'E' => extended = true,
                    b'i' => inplace = true,
                    _ => usage(),
                }
                k += 1;
            }
            i += 1;
        } else {
            break;
        }
    }
    if !have_e {
        if i >= argc {
            usage();
        }
        if collect_script(argv, argc, i, &mut script, &mut script_len, true).is_err() {
            exit(2);
        }
        i += 1;
    }
    let cmds = match parse_script(&script[..script_len], extended) {
        Ok(c) => c,
        Err(msg) => {
            error(b"", "script: ");
            write_all(STDERR_FILENO, msg.as_bytes());
            write_all(STDERR_FILENO, b"\n");
            exit(2);
        }
    };
    let mut files: [&CStr; MAX_FILES] = [c""; MAX_FILES];
    let mut nfiles = 0usize;
    while i < argc {
        if nfiles == MAX_FILES {
            write_all(STDERR_FILENO, b"sed: too many files\n");
            exit(2);
        }
        files[nfiles] = unsafe { arg(argv, i) };
        nfiles += 1;
        i += 1;
    }
    if inplace {
        if nfiles == 0 {
            write_all(STDERR_FILENO, b"sed: -i requires a file\n");
            exit(2);
        }
        let status = 0u64;
        let mut fi = 0usize;
        while fi < nfiles {
            let path = files[fi];
            if path.to_bytes() == b"-" {
                write_all(STDERR_FILENO, b"sed: -i cannot edit stdin\n");
                exit(2);
            }
            let atomic = match AtomicFile::create(path) {
                Ok(a) => a,
                Err(e) => {
                    error(b"", e);
                    write_all(STDERR_FILENO, b"\n");
                    exit(1);
                }
            };
            let mut input = SedInput::new(&files[fi..fi + 1]);
            match process_stream(&mut input, &cmds, atomic.fd(), suppress) {
                Ok(()) => {
                    if let Err(e) = atomic.commit(path) {
                        error(b"", e);
                        write_all(STDERR_FILENO, b"\n");
                        exit(1);
                    }
                }
                Err(()) => {
                    atomic.abort();
                    exit(1);
                }
            }
            fi += 1;
        }
        exit(status)
    }
    if nfiles == 0 {
        files[0] = c"-";
        nfiles = 1;
    }
    let mut input = SedInput::new(&files[..nfiles]);
    let status = match process_stream(&mut input, &cmds, STDOUT_FILENO, suppress) {
        Ok(()) => 0,
        Err(()) => 1,
    };
    exit(status)
}
