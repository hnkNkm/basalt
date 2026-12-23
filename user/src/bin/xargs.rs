//! `xargs [-0] [-n N] [-I STR] COMMAND [ARGS...]`: build and run COMMAND from
//! tokens read on stdin.
//!
//! Input is split on ASCII whitespace; single/double quotes group text and
//! backslash escapes the next byte (`-0` reads NUL-separated items with no
//! quote processing instead). Tokens are passed as additional arguments
//! after COMMAND ARGS..., at most the kernel's 16-argument limit per spawn
//! (initial arguments count toward the limit): with `-n N` each invocation
//! gets up to N tokens; without `-n` as many as fit. `-I STR` treats each
//! input line (or NUL item with `-0`) as one item and replaces every
//! occurrence of STR in the initial arguments (not the command word), running
//! COMMAND once per item. Quotes/backslash processing is skipped in `-I`
//! line mode.
//!
//! COMMAND is required (there is no default `echo` utility in the base
//! image; `echo.elf` is an interactive stdin demo): a bare name is searched
//! as `/NAME.elf` then `/bin/NAME.elf` (`NAME` itself if it already ends in
//! `.elf`), a name containing `/` as given (with `.elf` appended when that
//! is the existing file). The child's stdin is `/dev/null`. If the input has
//! no tokens, COMMAND runs once with only its initial arguments (except in
//! `-I` mode, where it runs once per item, so zero lines runs nothing).
//!
//! Limits: token/argument 255 bytes (`xargs: argument too long`, exit 1),
//! quotes must close and a trailing backslash is an error (exit 1), 16 argv
//! slots; command not found prints `xargs: <cmd>: not found` and exits 127;
//! any child with nonzero status makes xargs exit 1 (after finishing the
//! remaining batches); usage errors exit 2.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{
    arg, close, dup, dup2, exit, open_cstr, read, spawn, stat, wait_flags, write_all, Stat,
    KIND_FILE, MAX_ARGC, O_RDONLY, STDERR_FILENO, STDIN_FILENO,
};

const PATH_BUF: usize = 512;
const ARG_BUF: usize = 256; // max 255 bytes + NUL

fn error(msg: &str) {
    write_all(STDERR_FILENO, b"xargs: ");
    write_all(STDERR_FILENO, msg.as_bytes());
    write_all(STDERR_FILENO, b"\n");
}

fn error_arg(arg: &[u8], msg: &str) {
    write_all(STDERR_FILENO, b"xargs: ");
    write_all(STDERR_FILENO, arg);
    write_all(STDERR_FILENO, msg.as_bytes());
    write_all(STDERR_FILENO, b"\n");
}

fn usage() -> ! {
    write_all(
        STDERR_FILENO,
        b"usage: xargs [-0] [-n N] [-I STR] COMMAND [ARGS...]\n",
    );
    exit(2)
}

#[derive(Clone, Copy)]
struct ArgBuf {
    buf: [u8; ARG_BUF],
    len: usize,
}

impl ArgBuf {
    fn new() -> ArgBuf {
        ArgBuf {
            buf: [0; ARG_BUF],
            len: 0,
        }
    }

    fn set(&mut self, bytes: &[u8]) -> bool {
        if bytes.len() >= ARG_BUF {
            return false;
        }
        self.buf[..bytes.len()].copy_from_slice(bytes);
        self.buf[bytes.len()] = 0;
        self.len = bytes.len();
        true
    }

    fn cstr(&self) -> &CStr {
        // SAFETY: `buf[len]` is the NUL written by `set` and bytes contain
        // no interior NUL (input NULs only split items in `-0` mode).
        unsafe { CStr::from_bytes_with_nul_unchecked(&self.buf[..=self.len]) }
    }
}

struct Runner<'a> {
    path: &'a CStr,
    base: &'a [&'a CStr],
    limit: usize,
    replace: Option<&'a [u8]>,
    batch: [ArgBuf; MAX_ARGC],
    batch_n: usize,
    any_run: bool,
    failed: bool,
}

impl<'a> Runner<'a> {
    fn run_args(&mut self, args: &[&CStr]) -> Result<(), ()> {
        if args.len() > MAX_ARGC {
            error("too many arguments");
            return Err(());
        }
        let pid = spawn(self.path, args);
        if pid < 0 {
            error("cannot run command");
            return Err(());
        }
        let mut st = 0u64;
        let r = wait_flags(pid as u64, Some(&mut st), 0);
        if r != pid as i64 {
            error("wait failed");
            return Err(());
        }
        self.any_run = true;
        if st != 0 {
            self.failed = true;
        }
        Ok(())
    }

    fn flush_batch(&mut self) -> Result<(), ()> {
        if self.batch_n == 0 {
            return Ok(());
        }
        let base = self.base;
        let mut local = [ArgBuf::new(); MAX_ARGC];
        let mut k = 0usize;
        while k < self.batch_n {
            local[k] = self.batch[k];
            k += 1;
        }
        let cnt = self.batch_n;
        self.batch_n = 0;
        let mut args: [&CStr; MAX_ARGC] = [c""; MAX_ARGC];
        let mut n = 0usize;
        k = 0;
        while k < base.len() {
            args[n] = base[k];
            n += 1;
            k += 1;
        }
        k = 0;
        while k < cnt {
            args[n] = local[k].cstr();
            n += 1;
            k += 1;
        }
        self.run_args(&args[..n])
    }

    fn run_replaced(&mut self, item: &[u8]) -> Result<(), ()> {
        let needle = match self.replace {
            Some(s) => s,
            None => return Ok(()),
        };
        if self.base.is_empty() {
            return Ok(());
        }
        let base = self.base;
        let mut bufs = [ArgBuf::new(); MAX_ARGC];
        let mut k = 1usize;
        while k < base.len() {
            let src = base[k].to_bytes();
            if needle.is_empty() || !contains_sub(src, needle) {
                if !bufs[k].set(src) {
                    error("argument too long");
                    return Err(());
                }
            } else {
                let mut out = ArgBuf::new();
                let mut pos = 0usize;
                while let Some(found) = find_sub(src, needle, pos) {
                    let seg = &src[pos..found];
                    if out.len + seg.len() + item.len() >= ARG_BUF {
                        error("argument too long");
                        return Err(());
                    }
                    out.buf[out.len..out.len + seg.len()].copy_from_slice(seg);
                    out.len += seg.len();
                    out.buf[out.len..out.len + item.len()].copy_from_slice(item);
                    out.len += item.len();
                    pos = found + needle.len();
                }
                let tail = &src[pos..];
                if out.len + tail.len() >= ARG_BUF {
                    error("argument too long");
                    return Err(());
                }
                out.buf[out.len..out.len + tail.len()].copy_from_slice(tail);
                out.len += tail.len();
                out.buf[out.len] = 0;
                bufs[k] = out;
            }
            k += 1;
        }
        let mut args: [&CStr; MAX_ARGC] = [c""; MAX_ARGC];
        args[0] = base[0];
        k = 1;
        while k < base.len() {
            args[k] = bufs[k].cstr();
            k += 1;
        }
        self.run_args(&args[..base.len()])
    }

    fn push_token(&mut self, tok: &[u8]) -> Result<(), ()> {
        if self.replace.is_some() {
            return self.run_replaced(tok);
        }
        if tok.len() >= ARG_BUF {
            error("argument too long");
            return Err(());
        }
        if self.limit == 0 {
            error("too many arguments");
            return Err(());
        }
        if !self.batch[self.batch_n].set(tok) {
            error("argument too long");
            return Err(());
        }
        self.batch_n += 1;
        if self.batch_n >= self.limit {
            self.flush_batch()?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), ()> {
        if self.replace.is_some() {
            return Ok(());
        }
        if self.batch_n > 0 {
            return self.flush_batch();
        }
        if !self.any_run {
            let base = self.base;
            let mut args: [&CStr; MAX_ARGC] = [c""; MAX_ARGC];
            let mut n = 0usize;
            while n < base.len() && n < MAX_ARGC {
                args[n] = base[n];
                n += 1;
            }
            self.run_args(&args[..n])?;
        }
        Ok(())
    }
}

fn contains_sub(hay: &[u8], needle: &[u8]) -> bool {
    find_sub(hay, needle, 0).is_some()
}

fn find_sub(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from > hay.len() || needle.len() > hay.len() {
        return None;
    }
    let mut i = from;
    while i + needle.len() <= hay.len() {
        if &hay[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn resolve_command(word: &[u8], out: &mut [u8; PATH_BUF + 1]) -> Option<usize> {
    fn exists_file(out: &[u8], n: usize) -> bool {
        let mut buf = [0u8; PATH_BUF + 1];
        if n > PATH_BUF {
            return false;
        }
        buf[..n].copy_from_slice(&out[..n]);
        buf[n] = 0;
        // SAFETY: NUL at buf[n].
        let p = unsafe { CStr::from_bytes_with_nul_unchecked(&buf[..=n]) };
        let mut st = Stat { size: 0, kind: 0 };
        stat(p, &mut st) == 0 && st.kind == KIND_FILE as u64
    }
    let ext = word.len() >= 4 && &word[word.len() - 4..] == b".elf";
    if word.contains(&b'/') {
        if word.len() <= PATH_BUF {
            out[..word.len()].copy_from_slice(word);
            if exists_file(out, word.len()) {
                return Some(word.len());
            }
            if !ext && word.len() + 4 <= PATH_BUF {
                out[word.len()..word.len() + 4].copy_from_slice(b".elf");
                if exists_file(out, word.len() + 4) {
                    return Some(word.len() + 4);
                }
            }
        }
        return None;
    }
    let dirs: [&[u8]; 2] = [b"/", b"/bin/"];
    for d in dirs {
        let mut n = 0usize;
        if n + d.len() + word.len() + 4 > PATH_BUF {
            continue;
        }
        out[..d.len()].copy_from_slice(d);
        n += d.len();
        out[n..n + word.len()].copy_from_slice(word);
        n += word.len();
        if !ext {
            out[n..n + 4].copy_from_slice(b".elf");
            n += 4;
        }
        if exists_file(out, n) {
            return Some(n);
        }
    }
    None
}

fn parse_u64(s: &[u8]) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u64;
    for &c in s {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((c - b'0') as u64)?;
    }
    Some(v)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut nul = false;
    let mut n_opt: Option<usize> = None;
    let mut replace: Option<&[u8]> = None;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        if a == b"--" {
            i += 1;
            break;
        }
        if a.len() > 1 && a[0] == b'-' && a != b"-" {
            if a == b"-0" {
                nul = true;
                i += 1;
                continue;
            }
            if a == b"-n" || a.starts_with(b"-n") {
                let val = if a.len() > 2 {
                    &a[2..]
                } else {
                    i += 1;
                    if i >= argc {
                        usage();
                    }
                    unsafe { arg(argv, i) }.to_bytes()
                };
                match parse_u64(val) {
                    Some(v) if (1..=15).contains(&v) => n_opt = Some(v as usize),
                    _ => usage(),
                }
                i += 1;
                continue;
            }
            if a.starts_with(b"-I") {
                let val = if a.len() > 2 {
                    &a[2..]
                } else {
                    i += 1;
                    if i >= argc {
                        usage();
                    }
                    unsafe { arg(argv, i) }.to_bytes()
                };
                if val.is_empty() {
                    usage();
                }
                replace = Some(val);
                i += 1;
                continue;
            }
            usage();
        } else {
            break;
        }
    }
    if i >= argc {
        usage();
    }
    let cmd_idx = i;
    let base_len = argc - cmd_idx;
    if base_len > MAX_ARGC {
        usage();
    }
    let mut base: [&CStr; MAX_ARGC] = [c""; MAX_ARGC];
    let mut k = 0usize;
    while k < base_len {
        base[k] = unsafe { arg(argv, cmd_idx + k) };
        k += 1;
    }
    let mut path_buf = [0u8; PATH_BUF + 1];
    let word = base[0].to_bytes();
    let Some(pn) = resolve_command(word, &mut path_buf) else {
        error_arg(word, ": not found");
        exit(127);
    };
    path_buf[pn] = 0;
    // SAFETY: NUL written at path_buf[pn].
    let path = unsafe { CStr::from_bytes_with_nul_unchecked(&path_buf[..=pn]) };
    let available = MAX_ARGC - base_len;
    let limit = match n_opt {
        Some(n) => n.min(available),
        None => available,
    };
    // Keep stdin for reading on a descriptor >= 3; give the xargs process
    // (and therefore spawned commands) /dev/null as fd 0.
    let input_fd = dup(STDIN_FILENO);
    if input_fd < 0 {
        error("cannot duplicate stdin");
        exit(1);
    }
    let devnull = open_cstr(c"/dev/null", O_RDONLY);
    if devnull >= 0 {
        let _ = dup2(devnull as u64, STDIN_FILENO);
        let _ = close(devnull as u64);
    }
    let mut runner = Runner {
        path,
        base: &base[..base_len],
        limit,
        replace,
        batch: [ArgBuf::new(); MAX_ARGC],
        batch_n: 0,
        any_run: false,
        failed: false,
    };
    let line_mode = replace.is_some() && !nul;
    let mut tok = [0u8; ARG_BUF];
    let mut tlen = 0usize;
    let mut started = false;
    let mut quote = 0u8;
    let mut esc = false;
    let mut buf = [0u8; 4096];
    let mut failed = false;
    'read: loop {
        let n = read(input_fd as u64, &mut buf);
        if n < 0 {
            error("stdin: read error");
            failed = true;
            break;
        }
        if n == 0 {
            break;
        }
        let mut bi = 0usize;
        while bi < n as usize {
            let b = buf[bi];
            bi += 1;
            if b == 0 && !nul {
                error("NUL byte in input");
                failed = true;
                break 'read;
            }
            if line_mode {
                if b == b'\n' {
                    let mut a = 0usize;
                    let mut e = tlen;
                    while a < e && (tok[a] == b' ' || tok[a] == b'\t' || tok[a] == b'\r') {
                        a += 1;
                    }
                    while e > a
                        && (tok[e - 1] == b' ' || tok[e - 1] == b'\t' || tok[e - 1] == b'\r')
                    {
                        e -= 1;
                    }
                    if e > a && runner.push_token(&tok[a..e]).is_err() {
                        failed = true;
                        break 'read;
                    }
                    tlen = 0;
                } else {
                    if tlen >= ARG_BUF - 1 {
                        error("argument too long");
                        failed = true;
                        break 'read;
                    }
                    tok[tlen] = b;
                    tlen += 1;
                }
                continue;
            }
            if nul {
                if b == 0 {
                    if runner.push_token(&tok[..tlen]).is_err() {
                        failed = true;
                        break 'read;
                    }
                    tlen = 0;
                } else {
                    if tlen >= ARG_BUF - 1 {
                        error("argument too long");
                        failed = true;
                        break 'read;
                    }
                    tok[tlen] = b;
                    tlen += 1;
                }
                continue;
            }
            if esc {
                if tlen >= ARG_BUF - 1 {
                    error("argument too long");
                    failed = true;
                    break 'read;
                }
                tok[tlen] = b;
                tlen += 1;
                started = true;
                esc = false;
                continue;
            }
            if quote != 0 {
                if b == quote {
                    quote = 0;
                } else if b == b'\\' {
                    esc = true;
                } else {
                    if tlen >= ARG_BUF - 1 {
                        error("argument too long");
                        failed = true;
                        break 'read;
                    }
                    tok[tlen] = b;
                    tlen += 1;
                }
                continue;
            }
            match b {
                b'\'' | b'"' => {
                    quote = b;
                    started = true;
                }
                b'\\' => {
                    esc = true;
                    started = true;
                }
                b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c => {
                    if started {
                        if runner.push_token(&tok[..tlen]).is_err() {
                            failed = true;
                            break 'read;
                        }
                        tlen = 0;
                        started = false;
                    }
                }
                _ => {
                    if tlen >= ARG_BUF - 1 {
                        error("argument too long");
                        failed = true;
                        break 'read;
                    }
                    tok[tlen] = b;
                    tlen += 1;
                    started = true;
                }
            }
        }
    }
    if !failed {
        if line_mode {
            let mut a = 0usize;
            let mut e = tlen;
            while a < e && (tok[a] == b' ' || tok[a] == b'\t' || tok[a] == b'\r') {
                a += 1;
            }
            while e > a && (tok[e - 1] == b' ' || tok[e - 1] == b'\t' || tok[e - 1] == b'\r') {
                e -= 1;
            }
            if e > a && runner.push_token(&tok[a..e]).is_err() {
                failed = true;
            }
        } else if nul {
            if tlen > 0 && runner.push_token(&tok[..tlen]).is_err() {
                failed = true;
            }
        } else if quote != 0 {
            error("unmatched quote");
            failed = true;
        } else if esc {
            error("trailing backslash");
            failed = true;
        } else if started && runner.push_token(&tok[..tlen]).is_err() {
            failed = true;
        }
        if !failed && runner.finish().is_err() {
            failed = true;
        }
    }
    let _ = close(input_fd as u64);
    if failed {
        exit(1)
    }
    exit(if runner.failed { 1 } else { 0 })
}
