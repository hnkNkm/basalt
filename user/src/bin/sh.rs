//! User-space shell: the kernel's init program (started at boot, or later with
//! `run sh.elf`). Prints a one-line greeting, then reads a line from stdin one byte at a
//! time (echoing it itself, like the kernel shell) and runs it:
//!
//! - builtins (`exit`, `echo`, `help`, `pid`), or
//! - `<word>.elf` (the word itself when it already ends in `.elf`) with
//!   `argv = [word, args...]`, `wait`ed for. While a child runs the shell is
//!   blocked in `wait`, so the child owns stdin.
//!
//! A line is a pipeline of up to 4 stages separated by `|`, with `<` (stdin of
//! the first stage), `>` and `>>` (stdout of the last stage: create/truncate
//! or create/append) in any position, with or without surrounding spaces. The
//! redirections and pipes are made with `dup`-saved copies of the shell's own
//! fds 0 and 1: before each `spawn` the stage's input/output is `dup2`ed onto
//! 0/1 (the child inherits fds 0-2 by reference, higher fds are not
//! inherited), after it the saved fds are restored and every temporary fd is
//! closed, so the children hold the only pipe ends and EOF works. Builtins
//! honour `>`/`>>` the same way but cannot be pipeline stages.
//!
//! Every stage is added to the foreground set after its `spawn` (so Ctrl-C
//! kills the whole pipeline); the shell waits for all stages (any-child
//! `wait`, so neither end of a pipe has to exit first) and reports the last
//! stage's status when it is non-zero.
//!
//! No allocator: every buffer is a fixed array on the stack.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{
    close, dup, dup2, exit, getpid, kill, open_cstr, pipe, puts, read, set_foreground, spawn,
    wait, write, write_all, Line, MAX_ARGC, O_APPEND, O_CREAT, O_RDONLY, O_TRUNC, O_WRONLY,
    STDIN_FILENO, STDOUT_FILENO,
};

/// Longest input line, matching the kernel shell.
const MAX_LINE: usize = 128;
/// `MAX_LINE` + NUL for the last word.
const LINE_BUF: usize = MAX_LINE + 1;
/// The line with a space on each side of every operator (at most 3x as long)
/// plus the NUL.
const EXP_BUF: usize = LINE_BUF * 3 + 1;
/// Most tokens (words and operators) on a line.
const MAX_TOK: usize = 40;
/// Most pipeline stages.
const MAX_STAGES: usize = 4;
/// Path buffer: a `MAX_LINE`-byte word + `.elf` + NUL.
const PATH_BUF: usize = MAX_LINE + 5;

const HELP: &str = "builtins: exit [code], echo <args...>, help, pid\n\
any other word runs <word>.elf (or <word> if it ends in .elf) with the arguments\n\
cmd1 | cmd2 ..., < file, > file, >> file work for programs; echo honours > and >>\n";

/// Result of `read_line`.
enum Input {
    /// A complete line of this length is in the buffer.
    Line(usize),
    /// Ctrl-C (0x03) arrived: the partial line was discarded.
    Interrupted,
    /// stdin failed or reached EOF.
    Eof,
}

/// Read one line into `buf`, echoing as typed. Ctrl-C (the kernel delivers
/// 0x03 while nothing is foreground) prints `^C`, discards the line and ends
/// the read so the caller re-prompts.
///
/// `read(0, 1 byte)` returns as soon as one byte is queued, so editing keys
/// act immediately. Backspace (0x08, what `keyboard.rs` produces; 0x7f is
/// accepted too) drops the last byte and prints `\x08 \x08`: the framebuffer
/// console treats 0x08 as "move left and blank the cell" (the space and the
/// second 0x08 are then no-ops there), while a serial terminal needs the
/// space to erase the glyph, so both views stay readable.
fn read_line(buf: &mut [u8; LINE_BUF]) -> Input {
    let mut len = 0;
    let mut one = [0u8; 1];
    loop {
        if read(STDIN_FILENO, &mut one) <= 0 {
            return Input::Eof;
        }
        let b = one[0];
        match b {
            0x03 => {
                write(STDOUT_FILENO, b"^C\n");
                return Input::Interrupted;
            }
            b'\n' => {
                write(STDOUT_FILENO, b"\n");
                return Input::Line(len);
            }
            0x08 | 0x7f => {
                if len > 0 {
                    len -= 1;
                    write(STDOUT_FILENO, b"\x08 \x08");
                }
            }
            0x20..=0x7e => {
                if len < MAX_LINE {
                    buf[len] = b;
                    len += 1;
                    write(STDOUT_FILENO, &one);
                }
            }
            _ => {}
        }
    }
}

/// Copy `src[..len]` to `out`, putting a space on each side of `|`, `<`, `>`
/// and `>>` so they become separate words. Returns the new length.
fn expand(src: &[u8; LINE_BUF], len: usize, out: &mut [u8; EXP_BUF]) -> usize {
    let mut o = 0;
    let mut i = 0;
    while i < len {
        let c = src[i];
        if c == b'|' || c == b'<' || c == b'>' {
            out[o] = b' ';
            out[o + 1] = c;
            o += 2;
            if c == b'>' && i + 1 < len && src[i + 1] == b'>' {
                out[o] = b'>';
                o += 1;
                i += 1;
            }
            out[o] = b' ';
            o += 1;
        } else {
            out[o] = c;
            o += 1;
        }
        i += 1;
    }
    o
}

/// Split `buf[..len]` on spaces in place: every separator becomes a NUL and
/// each token's `[start, end)` range is stored (`buf[end]` is the NUL).
/// Returns the token count, or `None` for more than `MAX_TOK` tokens.
fn split(
    buf: &mut [u8; EXP_BUF],
    len: usize,
    starts: &mut [usize; MAX_TOK],
    ends: &mut [usize; MAX_TOK],
) -> Option<usize> {
    buf[len] = 0;
    let mut n = 0;
    let mut i = 0;
    while i < len {
        if buf[i] == b' ' {
            buf[i] = 0;
            i += 1;
            continue;
        }
        if n == MAX_TOK {
            return None;
        }
        starts[n] = i;
        while i < len && buf[i] != b' ' {
            i += 1;
        }
        ends[n] = i;
        if i < len {
            buf[i] = 0;
            i += 1;
        }
        n += 1;
    }
    Some(n)
}

/// `sh: <word>: <msg>` in one go (the word can be up to `MAX_LINE` bytes, more
/// than a `Line` holds, so it is written in pieces).
fn report(word: &[u8], msg: &str) {
    write(STDOUT_FILENO, b"sh: ");
    write(STDOUT_FILENO, word);
    write(STDOUT_FILENO, b": ");
    puts(msg);
}

/// Parse a decimal exit code.
fn parse_u64(s: &[u8]) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let mut v: u64 = 0;
    let mut i = 0;
    while i < s.len() {
        let d = s[i].wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        v = v.checked_mul(10)?.checked_add(d as u64)?;
        i += 1;
    }
    Some(v)
}

/// A parsed command line: token indices of the words of each stage and the
/// redirection targets.
struct Pipeline {
    stages: usize,
    /// Token indices of all words, stage after stage.
    words: [usize; MAX_TOK],
    /// First entry and length of each stage in `words`.
    first: [usize; MAX_STAGES],
    len: [usize; MAX_STAGES],
    infile: Option<usize>,
    outfile: Option<usize>,
    append: bool,
}

fn is_op(t: &[u8]) -> bool {
    t == b"|" || t == b"<" || t == b">" || t == b">>"
}

/// Parse tokens into stages and redirections. `Err` carries the message after
/// `sh: `.
fn parse(
    buf: &[u8; EXP_BUF],
    starts: &[usize; MAX_TOK],
    ends: &[usize; MAX_TOK],
    ntok: usize,
) -> Result<Pipeline, &'static str> {
    let tok = |i: usize| &buf[starts[i]..ends[i]];
    let mut p = Pipeline {
        stages: 1,
        words: [0; MAX_TOK],
        first: [0; MAX_STAGES],
        len: [0; MAX_STAGES],
        infile: None,
        outfile: None,
        append: false,
    };
    let mut nwords = 0;
    let mut out_stage = 0;
    let mut i = 0;
    while i < ntok {
        let t = tok(i);
        if t == b"|" {
            if p.len[p.stages - 1] == 0 {
                return Err("syntax error\n");
            }
            if p.stages == MAX_STAGES {
                return Err("too many pipeline stages (max 4)\n");
            }
            p.first[p.stages] = nwords;
            p.stages += 1;
        } else if t == b"<" || t == b">" || t == b">>" {
            if i + 1 >= ntok || is_op(tok(i + 1)) {
                return Err("syntax error\n");
            }
            i += 1;
            if t == b"<" {
                if p.stages != 1 || p.infile.is_some() {
                    return Err("syntax error\n");
                }
                p.infile = Some(i);
            } else {
                if p.outfile.is_some() {
                    return Err("syntax error\n");
                }
                p.outfile = Some(i);
                p.append = t == b">>";
                out_stage = p.stages;
            }
        } else {
            p.words[nwords] = i;
            nwords += 1;
            p.len[p.stages - 1] += 1;
        }
        i += 1;
    }
    if p.len[p.stages - 1] == 0 {
        return Err("syntax error\n");
    }
    // `>` belongs to the last stage only.
    if p.outfile.is_some() && out_stage != p.stages {
        return Err("syntax error\n");
    }
    Ok(p)
}

/// Spawn `<word>.elf` (or `<word>` when it already ends in `.elf`) with
/// `argv`; the child inherits the current fds 0-2. Returns the pid or -1.
fn spawn_word(word: &CStr, argv: &[&CStr]) -> i64 {
    let w = word.to_bytes();
    let mut path = [0u8; PATH_BUF];
    let mut n = 0;
    while n < w.len() {
        path[n] = w[n];
        n += 1;
    }
    let has_ext = n >= 4
        && path[n - 4] == b'.'
        && path[n - 3] == b'e'
        && path[n - 2] == b'l'
        && path[n - 1] == b'f';
    if !has_ext {
        let ext = b".elf";
        let mut k = 0;
        while k < ext.len() {
            path[n] = ext[k];
            n += 1;
            k += 1;
        }
    }
    path[n] = 0;
    // SAFETY: `path[..=n]` holds no interior NUL (words contain no NUL) and
    // ends with the NUL written above.
    let path = unsafe { CStr::from_bytes_with_nul_unchecked(&path[..=n]) };
    spawn(path, argv)
}

/// `close` for an fd that may be absent (-1).
fn close_opt(fd: i64) {
    if fd >= 0 {
        close(fd as u64);
    }
}

/// Open the redirection files of `p` (before anything is spawned). Prints
/// `sh: <file>: cannot open` and returns `None` on failure; otherwise the fds
/// (-1 = none).
fn open_redirs(
    buf: &[u8; EXP_BUF],
    starts: &[usize; MAX_TOK],
    ends: &[usize; MAX_TOK],
    p: &Pipeline,
) -> Option<(i64, i64)> {
    // SAFETY (both): `split` wrote a NUL at `ends[i]` and words hold no NUL.
    let name = |i: usize| unsafe { CStr::from_bytes_with_nul_unchecked(&buf[starts[i]..=ends[i]]) };
    let mut infd = -1;
    if let Some(t) = p.infile {
        infd = open_cstr(name(t), O_RDONLY);
        if infd < 0 {
            report(name(t).to_bytes(), "cannot open\n");
            return None;
        }
    }
    let mut outfd = -1;
    if let Some(t) = p.outfile {
        let mode = if p.append { O_APPEND } else { O_TRUNC };
        outfd = open_cstr(name(t), O_WRONLY | O_CREAT | mode);
        if outfd < 0 {
            close_opt(infd);
            report(name(t).to_bytes(), "cannot open\n");
            return None;
        }
    }
    Some((infd, outfd))
}

/// Run builtin `argv` (with stdout possibly redirected by the caller).
fn run_builtin(argv: &[&CStr]) {
    let cmd = argv[0].to_bytes();
    let argc = argv.len();
    if cmd == b"exit" {
        if argc == 1 {
            exit(0);
        }
        match parse_u64(argv[1].to_bytes()) {
            Some(code) if argc == 2 => exit(code),
            _ => puts("sh: exit: numeric argument required\n"),
        };
    } else if cmd == b"echo" {
        let mut i = 1;
        while i < argc {
            if i > 1 {
                write_all(STDOUT_FILENO, b" ");
            }
            write_all(STDOUT_FILENO, argv[i].to_bytes());
            i += 1;
        }
        write_all(STDOUT_FILENO, b"\n");
    } else if cmd == b"help" {
        puts(HELP);
    } else if cmd == b"pid" {
        Line::new().num(getpid() as u64).str("\n").flush();
    }
}

fn is_builtin(cmd: &[u8]) -> bool {
    cmd == b"exit" || cmd == b"echo" || cmd == b"help" || cmd == b"pid"
}

/// Wait for `n` children (any order, so a writer blocked on a pipe whose
/// reader exited, or the reverse, is always reaped); returns the status of
/// `last_pid` (0 if it was not among them).
fn reap(n: usize, last_pid: u64) -> u64 {
    let mut last_status = 0;
    let mut got = 0;
    while got < n {
        let mut status = 0u64;
        let r = wait(0, Some(&mut status));
        if r < 0 {
            break;
        }
        got += 1;
        if r as u64 == last_pid {
            last_status = status;
        }
    }
    last_status
}

/// Run one parsed line.
fn run_line(
    buf: &[u8; EXP_BUF],
    starts: &[usize; MAX_TOK],
    ends: &[usize; MAX_TOK],
    p: &Pipeline,
) {
    // argv of every stage as C strings.
    let mut argv = [[c""; MAX_ARGC]; MAX_STAGES];
    let mut s = 0;
    while s < p.stages {
        if p.len[s] > MAX_ARGC {
            puts("sh: too many arguments (max 16)\n");
            return;
        }
        let mut k = 0;
        while k < p.len[s] {
            let t = p.words[p.first[s] + k];
            // SAFETY: `split` wrote a NUL at `ends[t]` and words hold no NUL.
            argv[s][k] = unsafe { CStr::from_bytes_with_nul_unchecked(&buf[starts[t]..=ends[t]]) };
            k += 1;
        }
        s += 1;
    }

    // Builtins: single stage only, stdout redirection around the call.
    s = 0;
    while s < p.stages {
        if is_builtin(argv[s][0].to_bytes()) && p.stages > 1 {
            report(argv[s][0].to_bytes(), "builtin cannot be used in a pipeline\n");
            return;
        }
        s += 1;
    }
    let Some((infd, outfd)) = open_redirs(buf, starts, ends, p) else {
        return;
    };
    if is_builtin(argv[0][0].to_bytes()) {
        let mut saved = -1;
        if outfd >= 0 {
            saved = dup(STDOUT_FILENO);
            dup2(outfd as u64, STDOUT_FILENO);
        }
        close_opt(outfd);
        close_opt(infd);
        run_builtin(&argv[0][..p.len[0]]);
        if saved >= 0 {
            dup2(saved as u64, STDOUT_FILENO); // drops the file: flushed here
            close(saved as u64);
        }
        return;
    }

    // Pipeline. `saved_in`/`saved_out` are the shell's own 0 and 1.
    let saved_in = dup(STDIN_FILENO);
    let saved_out = dup(STDOUT_FILENO);
    let mut pids = [0u64; MAX_STAGES];
    let mut spawned = 0;
    let mut prev_rd: i64 = -1;
    let mut failed = false;
    s = 0;
    while s < p.stages {
        let (mut rd_next, mut wr) = (-1i64, -1i64);
        if s + 1 < p.stages {
            let Some((r, w)) = pipe() else {
                puts("sh: cannot create a pipe\n");
                failed = true;
                break;
            };
            rd_next = r as i64;
            wr = w as i64;
        }
        let in_src = if s == 0 { infd } else { prev_rd };
        let out_src = if s + 1 < p.stages { wr } else { outfd };
        if in_src >= 0 {
            dup2(in_src as u64, STDIN_FILENO);
        }
        if out_src >= 0 {
            dup2(out_src as u64, STDOUT_FILENO);
        }
        let pid = spawn_word(argv[s][0], &argv[s][..p.len[s]]);
        // Restore the shell's fds and drop this stage's pipe ends: the child
        // now holds the only references.
        dup2(saved_in as u64, STDIN_FILENO);
        dup2(saved_out as u64, STDOUT_FILENO);
        close_opt(wr);
        close_opt(prev_rd);
        prev_rd = rd_next;
        if pid < 0 {
            report(argv[s][0].to_bytes(), "not found\n");
            failed = true;
            break;
        }
        // The stage joins the foreground set: Ctrl-C kills the pipeline.
        set_foreground(pid as u64);
        pids[spawned] = pid as u64;
        spawned += 1;
        s += 1;
    }
    close_opt(prev_rd);
    close_opt(infd);
    close_opt(outfd);
    close_opt(saved_in);
    close_opt(saved_out);

    if failed {
        // Abort: kill what already runs, then reap it so nothing is leaked.
        let mut k = 0;
        while k < spawned {
            kill(pids[k]);
            k += 1;
        }
        reap(spawned, 0);
        set_foreground(0);
        return;
    }
    let status = reap(spawned, pids[spawned - 1]);
    set_foreground(0);
    if status != 0 {
        let w = argv[p.stages - 1][0].to_bytes();
        write(STDOUT_FILENO, b"sh: ");
        write(STDOUT_FILENO, w);
        Line::new()
            .str(": exited with status ")
            .num(status)
            .str("\n")
            .flush();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn _start(_argc: usize, _argv: *const *const c_char) -> ! {
    let mut buf = [0u8; LINE_BUF];
    let mut exp = [0u8; EXP_BUF];
    let mut starts = [0usize; MAX_TOK];
    let mut ends = [0usize; MAX_TOK];
    puts("sh: type 'help' for commands, 'exit' for the kernel shell\n");
    loop {
        set_foreground(0);
        puts("$ ");
        let len = match read_line(&mut buf) {
            Input::Line(len) => len,
            Input::Interrupted => continue,
            Input::Eof => exit(1),
        };
        let elen = expand(&buf, len, &mut exp);
        let Some(ntok) = split(&mut exp, elen, &mut starts, &mut ends) else {
            puts("sh: too many arguments (max 16)\n");
            continue;
        };
        if ntok == 0 {
            continue;
        }
        match parse(&exp, &starts, &ends, ntok) {
            Ok(p) => run_line(&exp, &starts, &ends, &p),
            Err(msg) => {
                puts("sh: ");
                puts(msg);
            }
        }
    }
}
