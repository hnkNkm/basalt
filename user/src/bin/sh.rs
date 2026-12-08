//! User-space shell: the kernel's init program (started at boot, or later with
//! `run sh.elf`). Prints a one-line greeting, then reads a line from stdin one byte at a
//! time (echoing it itself, like the kernel shell) and runs it:
//!
//! - builtins (`exit`, `echo`, `help`, `pid`, `cd`, `pwd`, `exec`, `jobs`, `fg`), or
//! - a command: a word without `/` is searched as `<word>.elf` (the word
//!   itself when it already ends in `.elf`) in `/`, then `/bin`; a word with
//!   `/` is a path used as given (relative to the current directory), with
//!   `.elf` appended unless it ends in `.elf` or names an existing file.
//!   The command is `spawn`ed with `argv = [word, args...]` and `wait`ed
//!   for. While a child runs the shell is blocked in `wait`, so the child
//!   owns stdin. The current directory is per process (`cd`/`pwd`) and
//!   inherited by children, so commands found in `/` still run after `cd`.
//!   `exec <cmd> [args]` replaces the shell itself with the command (same
//!   lookup, `SYS_EXEC`; the descriptors 0/1/2 and any other unflagged fd
//!   stay open in the new image).
//!
//! A line is a pipeline of up to 4 stages separated by `|`, with `<` (stdin of
//! the first stage), `>` and `>>` (stdout of the last stage: create/truncate
//! or create/append) in any position, with or without surrounding spaces. The
//! redirections and pipes are made with `dup`-saved copies of the shell's own
//! fds 0 and 1: before each `spawn` the stage's input/output is `dup2`ed onto
//! 0/1 (the child inherits fds 0-2 by reference, higher fds are not
//! inherited), after it the saved fds are restored and every temporary fd is
//! closed, so the children hold the only pipe ends and EOF works. Every
//! internal descriptor the shell keeps (the script file, the `dup`-saved 0/1,
//! the redirection files and the pipe ends) is marked `FD_CLOEXEC`, so the
//! `exec` builtin cannot leak it into the new image. Builtins honour `>`/`>>`
//! the same way but cannot be pipeline stages.
//!
//! Every stage is added to the foreground set after its `spawn` (so Ctrl-C
//! kills the whole pipeline); the shell waits for all stages (any-child
//! `wait`, so neither end of a pipe has to exit first) and reports the last
//! stage's status when it is non-zero.
//!
//! A line ending in `&` runs in the background (a pipeline or redirections
//! work too; a builtin ignores the `&` and runs in the foreground): the stages
//! are spawned, not waited for and not added to the foreground set (Ctrl-C
//! does not touch them), and the shell prints `[N] <pid>` (the last stage's
//! pid) and prompts again. Before each prompt it reaps finished jobs with
//! `WNOHANG` and prints `[N] done (status S)` (S = the last stage's status).
//! `jobs` lists the running ones (`[N] <pid> running <command>`), `fg [N]`
//! (default: the highest-numbered job) makes a job the foreground set and
//! waits for it; `kill [-SIG] <pid>` is the external `kill.elf`. Background
//! jobs share the terminal with the shell and with each other: there is no
//! SIGTTIN, so a background reader of stdin competes with the shell for keys.
//!
//! Script mode (`sh <file>`) runs a file through a 1 KiB reader on an fd >= 3.
//! Ctrl-C during a script interrupts only the current foreground child (the
//! shell calls `setfg(0)` at every line and `setfg(stage)` around a child), so
//! the script continues with the next line; a background job started by the
//! script outlives it at EOF, exactly as with an interactive shell.
//!
//! No allocator: every buffer is a fixed array on the stack.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{
    arg, chdir, close, dup, dup2, exec, exit, getcwd, getpid, kill, open_cstr, pipe_flags, puts,
    read, set_cloexec, set_foreground, spawn, stat, wait, wait_nohang, write, write_all, Line,
    Stat, CWD_MAX, KIND_FILE, MAX_ARGC, O_APPEND, O_CLOEXEC, O_CREAT, O_RDONLY, O_TRUNC, O_WRONLY,
    SIGKILL, STDIN_FILENO, STDOUT_FILENO,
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
/// Path buffer for command lookup: `/bin/` + a `MAX_LINE`-byte word + `.elf`
/// + NUL.
const PATH_BUF: usize = MAX_LINE + 16;
/// Directories searched for a command word without `/`, in order.
const SEARCH_DIRS: [&[u8]; 2] = [b"/", b"/bin/"];

const HELP: &str = "builtins: exit [code], echo <args...>, help, pid, cd [dir], pwd, exec <cmd> [args...], jobs, fg [N]\n\
a command word runs <word>.elf from / or /bin (a word with / is a path; .elf is added when missing)\n\
cmd1 | cmd2 ..., < file, > file, >> file work for programs; builtins honour > and >>\n\
a trailing & runs the command in the background ([N] <pid>; jobs, fg [N]); kill [-SIG] <pid> signals a process\n";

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
            0x20..=0x7e if len < MAX_LINE => {
                buf[len] = b;
                len += 1;
                write(STDOUT_FILENO, &one);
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

/// `sh: <cmd>: <arg>: <msg>` in pieces (see `report`).
fn report_arg(cmd: &[u8], arg: &[u8], msg: &str) {
    write(STDOUT_FILENO, b"sh: ");
    write(STDOUT_FILENO, cmd);
    write(STDOUT_FILENO, b": ");
    write(STDOUT_FILENO, arg);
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

/// Append `src` to `out[*n..]`.
fn put(out: &mut [u8; PATH_BUF], n: &mut usize, src: &[u8]) {
    let mut k = 0;
    while k < src.len() {
        out[*n] = src[k];
        *n += 1;
        k += 1;
    }
}

/// Whether `out[..=n]` (NUL-terminated at `n`) names an existing regular file.
fn is_file(out: &[u8; PATH_BUF], n: usize) -> bool {
    // SAFETY: `out[n]` is the NUL and words contain no other NUL.
    let path = unsafe { CStr::from_bytes_with_nul_unchecked(&out[..=n]) };
    let mut st = Stat { size: 0, kind: 0 };
    stat(path, &mut st) == 0 && st.kind == KIND_FILE as u64
}

/// Command lookup: build the program path for `word` in `out` (NUL at the
/// returned length). A word with `/` is used as given, with `.elf` appended
/// unless it already ends in `.elf` or exists as a file without it. Any other
/// word is `<dir><word>[.elf]` for the first of `/`, `/bin/` where that file
/// exists (`.elf` is appended unless the word already ends in it). `None`
/// when nothing matches.
fn find_cmd(word: &[u8], out: &mut [u8; PATH_BUF]) -> Option<usize> {
    let ext = word.len() >= 4 && word[word.len() - 4..] == *b".elf";
    let mut n = 0;
    if word.contains(&b'/') {
        put(out, &mut n, word);
        out[n] = 0;
        if !ext && !is_file(out, n) {
            put(out, &mut n, b".elf");
            out[n] = 0;
        }
        return Some(n);
    }
    let mut d = 0;
    while d < SEARCH_DIRS.len() {
        n = 0;
        put(out, &mut n, SEARCH_DIRS[d]);
        put(out, &mut n, word);
        if !ext {
            put(out, &mut n, b".elf");
        }
        out[n] = 0;
        if is_file(out, n) {
            return Some(n);
        }
        d += 1;
    }
    None
}

/// Spawn the program `word` resolves to (`find_cmd`) with `argv`; the child
/// inherits the current fds 0-2 and the current directory. Returns the pid or
/// -1 (also when no program was found).
fn spawn_word(word: &CStr, argv: &[&CStr]) -> i64 {
    let mut path = [0u8; PATH_BUF];
    let Some(n) = find_cmd(word.to_bytes(), &mut path) else {
        return -1;
    };
    // SAFETY: `find_cmd` wrote a NUL at `path[n]` and words hold no other NUL.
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
        infd = open_cstr(name(t), O_RDONLY | O_CLOEXEC);
        if infd < 0 {
            report(name(t).to_bytes(), "cannot open\n");
            return None;
        }
    }
    let mut outfd = -1;
    if let Some(t) = p.outfile {
        let mode = if p.append { O_APPEND } else { O_TRUNC };
        outfd = open_cstr(name(t), O_WRONLY | O_CREAT | mode | O_CLOEXEC);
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
    } else if cmd == b"pwd" {
        let mut buf = [0u8; CWD_MAX + 1];
        let n = getcwd(&mut buf);
        if n >= 0 {
            write_all(STDOUT_FILENO, &buf[..n as usize]);
            write_all(STDOUT_FILENO, b"\n");
        }
    } else if cmd == b"cd" {
        if argc > 2 {
            report(b"cd", "too many arguments\n");
            return;
        }
        let dir = if argc == 2 { argv[1] } else { c"/" };
        if chdir(dir) < 0 {
            report_arg(b"cd", dir.to_bytes(), "not found\n");
        }
    } else if cmd == b"exec" {
        if argc < 2 {
            puts("usage: exec <cmd> [args...]\n");
            return;
        }
        let mut path = [0u8; PATH_BUF];
        if let Some(n) = find_cmd(argv[1].to_bytes(), &mut path) {
            // SAFETY: `find_cmd` wrote a NUL at `path[n]`.
            let p = unsafe { CStr::from_bytes_with_nul_unchecked(&path[..=n]) };
            // The new image takes over the terminal: make it the foreground
            // process (the shell's pid is kept) so Ctrl-C reaches it.
            set_foreground(getpid() as u64);
            exec(p, &argv[1..]);
            set_foreground(0);
        }
        // `exec` returns only on failure.
        report_arg(b"exec", argv[1].to_bytes(), "not found\n");
    } else if cmd == b"jobs" {
        reap_jobs();
        let mut i = 0;
        while i < MAX_JOBS {
            let j = &jobs()[i];
            if j.used {
                Line::new()
                    .str("[")
                    .num(i as u64 + 1)
                    .str("] ")
                    .num(j.pids[j.n - 1])
                    .str(" running ")
                    .bytes(&j.name[..j.name_len])
                    .str("\n")
                    .flush();
            }
            i += 1;
        }
    } else if cmd == b"fg" {
        run_fg(argv);
    }
}

fn is_builtin(cmd: &[u8]) -> bool {
    cmd == b"exit"
        || cmd == b"echo"
        || cmd == b"help"
        || cmd == b"pid"
        || cmd == b"cd"
        || cmd == b"pwd"
        || cmd == b"exec"
        || cmd == b"jobs"
        || cmd == b"fg"
}

/// Most background jobs.
const MAX_JOBS: usize = 8;
/// Longest command name kept for `jobs`.
const NAME_MAX: usize = 15;

/// A background job: the stages of one command line.
#[derive(Clone, Copy)]
struct Job {
    used: bool,
    /// Stage count and their pids; `done[i]` once stage `i` was reaped.
    n: usize,
    pids: [u64; MAX_STAGES],
    done: [bool; MAX_STAGES],
    /// Exit status of the last stage (valid once it is done; `STATUS_UNKNOWN`
    /// when the stage vanished without a status being recorded).
    status: u64,
    name: [u8; NAME_MAX],
    name_len: usize,
}

const NO_JOB: Job = Job {
    used: false,
    n: 0,
    pids: [0; MAX_STAGES],
    done: [false; MAX_STAGES],
    status: 0,
    name: [0; NAME_MAX],
    name_len: 0,
};

/// `Job::status` of a last stage that was found gone with no status.
const STATUS_UNKNOWN: u64 = u64::MAX;

/// Append a status to a line: the number, or `?` when it is unknown.
fn add_status(l: &mut Line, s: u64) -> &mut Line {
    if s == STATUS_UNKNOWN {
        l.str("?")
    } else {
        l.num(s)
    }
}

/// The job table. The shell is single-threaded (no signal handlers), so a
/// plain static is the allocation-free home for it.
static mut JOBS: [Job; MAX_JOBS] = [NO_JOB; MAX_JOBS];

#[allow(clippy::deref_addrof)] // static-mut accessor uses &raw, never a plain reference
fn jobs() -> &'static mut [Job; MAX_JOBS] {
    // SAFETY: one thread, and no reference is kept across a call.
    unsafe { &mut *(&raw mut JOBS) }
}

fn job_finished(j: &Job) -> bool {
    let mut i = 0;
    while i < j.n {
        if !j.done[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// `pid` (just reaped by a `wait`) belongs to a background job: record its
/// status there. False when no job has this pid (a foreground stage).
fn job_note(pid: u64, status: u64) -> bool {
    let mut i = 0;
    while i < MAX_JOBS {
        let j = &mut jobs()[i];
        if j.used {
            let mut k = 0;
            while k < j.n {
                if j.pids[k] == pid && !j.done[k] {
                    j.done[k] = true;
                    if k == j.n - 1 {
                        j.status = status;
                    }
                    return true;
                }
                k += 1;
            }
        }
        i += 1;
    }
    false
}

/// Poll every running job with `WNOHANG`; print `[N] done (status S)` for the
/// ones that finished (also those a foreground `wait` already reaped) and
/// free their slots. Called before each prompt.
fn reap_jobs() {
    let mut i = 0;
    while i < MAX_JOBS {
        if jobs()[i].used {
            let mut k = 0;
            while k < jobs()[i].n {
                let (pid, done) = (jobs()[i].pids[k], jobs()[i].done[k]);
                if !done {
                    let mut st = 0u64;
                    let r = wait_nohang(pid, Some(&mut st));
                    if r == pid as i64 {
                        job_note(pid, st);
                    } else if r < 0 {
                        // Gone and no status recorded by whoever reaped it.
                        jobs()[i].done[k] = true;
                        if k == jobs()[i].n - 1 {
                            jobs()[i].status = STATUS_UNKNOWN;
                        }
                    }
                }
                k += 1;
            }
            if job_finished(&jobs()[i]) {
                add_status(
                    Line::new()
                        .str("[")
                        .num(i as u64 + 1)
                        .str("] done (status "),
                    jobs()[i].status,
                )
                .str(")\n")
                .flush();
                jobs()[i] = NO_JOB;
            }
        }
        i += 1;
    }
}

/// Register a job; its number is the lowest free one. `None` when the table
/// is full.
fn add_job(pids: &[u64], name: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < MAX_JOBS {
        if !jobs()[i].used {
            let j = &mut jobs()[i];
            *j = NO_JOB;
            j.used = true;
            j.n = pids.len();
            let mut k = 0;
            while k < pids.len() {
                j.pids[k] = pids[k];
                k += 1;
            }
            let n = if name.len() < NAME_MAX {
                name.len()
            } else {
                NAME_MAX
            };
            j.name[..n].copy_from_slice(&name[..n]);
            j.name_len = n;
            return Some(i);
        }
        i += 1;
    }
    None
}

/// `fg [N]`: bring job N (default: the highest-numbered) to the foreground:
/// its running stages join the foreground set (Ctrl-C reaches them) and the
/// shell waits for all of them. Reports a non-zero status like a foreground
/// command; a job that had already finished is just reported as done.
fn run_fg(argv: &[&CStr]) {
    let mut idx = MAX_JOBS;
    if argv.len() > 2 {
        report(b"fg", "too many arguments\n");
        return;
    }
    if argv.len() == 2 {
        match parse_u64(argv[1].to_bytes()) {
            Some(n) if n >= 1 && (n as usize) <= MAX_JOBS && jobs()[n as usize - 1].used => {
                idx = n as usize - 1;
            }
            _ => {
                report(b"fg", "no such job\n");
                return;
            }
        }
    } else {
        let mut i = 0;
        while i < MAX_JOBS {
            if jobs()[i].used {
                idx = i;
            }
            i += 1;
        }
        if idx == MAX_JOBS {
            report(b"fg", "no current job\n");
            return;
        }
    }
    let mut k = 0;
    while k < jobs()[idx].n {
        if !jobs()[idx].done[k] {
            set_foreground(jobs()[idx].pids[k]);
        }
        k += 1;
    }
    while !job_finished(&jobs()[idx]) {
        let mut st = 0u64;
        let r = wait(0, Some(&mut st));
        if r < 0 {
            break;
        }
        job_note(r as u64, st);
    }
    set_foreground(0);
    if !job_finished(&jobs()[idx]) {
        // `wait` failed while a stage may still run: keep the job (so
        // `jobs`/`kill` can still reach it and the prompt reaper retries).
        report(b"fg", "wait failed, the job is still running\n");
        return;
    }
    let (status, name_len) = (jobs()[idx].status, jobs()[idx].name_len);
    if status != 0 {
        write(STDOUT_FILENO, b"sh: ");
        write(STDOUT_FILENO, &jobs()[idx].name[..name_len]);
        add_status(Line::new().str(": exited with status "), status)
            .str("\n")
            .flush();
    }
    jobs()[idx] = NO_JOB;
}

/// Wait for `n` foreground children (any order, so a writer blocked on a pipe
/// whose reader exited, or the reverse, is always reaped); returns the status
/// of `last_pid` (0 if it was not among them). A background job that exits
/// meanwhile is recorded in the job table and not counted.
fn reap(n: usize, last_pid: u64) -> u64 {
    let mut last_status = 0;
    let mut got = 0;
    while got < n {
        let mut status = 0u64;
        let r = wait(0, Some(&mut status));
        if r < 0 {
            break;
        }
        if job_note(r as u64, status) {
            continue;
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
    background: bool,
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
            report(
                argv[s][0].to_bytes(),
                "builtin cannot be used in a pipeline\n",
            );
            return;
        }
        s += 1;
    }
    // A background pipeline needs a free job slot before anything starts.
    if background && !is_builtin(argv[0][0].to_bytes()) && jobs().iter().all(|j| j.used) {
        puts("sh: too many jobs\n");
        return;
    }
    let Some((infd, outfd)) = open_redirs(buf, starts, ends, p) else {
        return;
    };
    if is_builtin(argv[0][0].to_bytes()) {
        let mut saved = -1;
        if outfd >= 0 {
            saved = dup(STDOUT_FILENO);
            if saved >= 0 {
                set_cloexec(saved as u64, true);
            }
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
    if saved_in >= 0 {
        set_cloexec(saved_in as u64, true);
    }
    let saved_out = dup(STDOUT_FILENO);
    if saved_out >= 0 {
        set_cloexec(saved_out as u64, true);
    }
    let mut pids = [0u64; MAX_STAGES];
    let mut spawned = 0;
    let mut prev_rd: i64 = -1;
    let mut failed = false;
    s = 0;
    while s < p.stages {
        let (mut rd_next, mut wr) = (-1i64, -1i64);
        if s + 1 < p.stages {
            let Some((r, w)) = pipe_flags(O_CLOEXEC) else {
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
        // A foreground stage joins the foreground set: Ctrl-C kills the
        // pipeline. A background stage does not.
        if !background {
            set_foreground(pid as u64);
        }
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
            kill(pids[k], SIGKILL);
            k += 1;
        }
        reap(spawned, 0);
        set_foreground(0);
        return;
    }
    if background {
        // Not waited for, not in the foreground set (Ctrl-C leaves it alone).
        if let Some(i) = add_job(&pids[..spawned], argv[0][0].to_bytes()) {
            Line::new()
                .str("[")
                .num(i as u64 + 1)
                .str("] ")
                .num(pids[spawned - 1])
                .str("\n")
                .flush();
        }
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

/// Bytes read from the script file per syscall. The script fd is at least 3,
/// so spawned children (which inherit only 0-2) keep the console as stdin.
const SCRIPT_CHUNK: usize = 1024;

/// A script opened by `sh <file>`. Lines are read through a chunk buffer (one
/// `read` per KiB, not one per byte), CR/LF is stripped, and only complete,
/// non-blank, non-comment lines are returned; the caller prints the `$ line`
/// transcript exactly as the interactive loop would.
struct ScriptReader<'a> {
    fd: u64,
    path: &'a CStr,
    buf: [u8; SCRIPT_CHUNK],
    pos: usize,
    len: usize,
    eof: bool,
}

impl<'a> ScriptReader<'a> {
    fn byte(&mut self) -> Option<u8> {
        if self.pos == self.len {
            if self.eof {
                return None;
            }
            let n = read(self.fd, &mut self.buf);
            if n <= 0 {
                self.eof = true;
                return None;
            }
            self.pos = 0;
            self.len = n as usize;
        }
        let b = self.buf[self.pos];
        self.pos += 1;
        Some(b)
    }

    /// Next raw line (without CR/LF); `None` at EOF. The second value says
    /// the line did not fit in `MAX_LINE`: the caller reports it and skips the
    /// line instead of executing a silently truncated command.
    fn line(&mut self, out: &mut [u8; LINE_BUF]) -> Option<(usize, bool)> {
        let mut n = 0;
        let mut any = false;
        let mut truncated = false;
        while let Some(b) = self.byte() {
            any = true;
            if b == b'\n' {
                return Some((n, truncated));
            }
            if b == b'\r' {
                continue;
            }
            if n < MAX_LINE {
                out[n] = b;
                n += 1;
            } else {
                truncated = true;
            }
        }
        if any {
            Some((n, truncated))
        } else {
            None
        }
    }

    fn line_too_long(&self) {
        write_all(STDOUT_FILENO, b"sh: ");
        write_all(STDOUT_FILENO, self.path.to_bytes());
        write_all(STDOUT_FILENO, b": line too long\n");
    }

    /// Next line to execute: blank lines and `#` comments are skipped without
    /// being echoed. A visible line is printed as `$ ` + line + newline.
    fn next_visible_line(&mut self, out: &mut [u8; LINE_BUF]) -> Option<usize> {
        loop {
            let (n, too_long) = self.line(out)?;
            if too_long {
                self.line_too_long();
                continue;
            }
            let mut first = 0;
            while first < n && matches!(out[first], b' ' | b'\t') {
                first += 1;
            }
            if first == n || out[first] == b'#' {
                continue;
            }
            write_all(STDOUT_FILENO, b"$ ");
            write_all(STDOUT_FILENO, &out[..n]);
            write_all(STDOUT_FILENO, b"\n");
            return Some(n);
        }
    }
}

fn script_done(path: &CStr) {
    write_all(STDOUT_FILENO, b"sh: script ");
    write_all(STDOUT_FILENO, path.to_bytes());
    write_all(STDOUT_FILENO, b" done\n");
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut buf = [0u8; LINE_BUF];
    let mut exp = [0u8; EXP_BUF];
    let mut starts = [0usize; MAX_TOK];
    let mut ends = [0usize; MAX_TOK];
    let script_path = if argc >= 2 {
        Some(unsafe { arg(argv, 1) })
    } else {
        None
    };
    let mut script = script_path.map(|path| {
        let fd = open_cstr(path, O_RDONLY | O_CLOEXEC);
        if fd < 0 {
            report(path.to_bytes(), "cannot open\n");
            exit(1);
        }
        ScriptReader {
            fd: fd as u64,
            path,
            buf: [0; SCRIPT_CHUNK],
            pos: 0,
            len: 0,
            eof: false,
        }
    });
    if script.is_none() {
        puts("sh: type 'help' for commands, 'exit' for the kernel shell\n");
    }
    loop {
        set_foreground(0);
        reap_jobs();
        let len = match script.as_mut() {
            Some(sc) => match sc.next_visible_line(&mut buf) {
                Some(n) => n,
                None => {
                    // EOF ends the script with status 0. `exit` is a builtin
                    // and terminates before this point, so it prints no done
                    // marker.
                    script_done(sc.path);
                    exit(0)
                }
            },
            None => {
                puts("$ ");
                match read_line(&mut buf) {
                    Input::Line(len) => len,
                    Input::Interrupted => continue,
                    Input::Eof => exit(1),
                }
            }
        };
        // A trailing `&` (after optional spaces) marks a background command.
        let mut len = len;
        let mut background = false;
        let mut e = len;
        while e > 0 && buf[e - 1] == b' ' {
            e -= 1;
        }
        if e > 0 && buf[e - 1] == b'&' {
            background = true;
            len = e - 1;
        }
        let elen = expand(&buf, len, &mut exp);
        let Some(ntok) = split(&mut exp, elen, &mut starts, &mut ends) else {
            puts("sh: too many arguments (max 16)\n");
            continue;
        };
        if ntok == 0 {
            if background {
                puts("sh: syntax error\n");
            }
            continue;
        }
        match parse(&exp, &starts, &ends, ntok) {
            Ok(p) => run_line(&exp, &starts, &ends, &p, background),
            Err(msg) => {
                puts("sh: ");
                puts(msg);
            }
        }
    }
}
