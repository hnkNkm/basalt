//! User-space shell: the kernel's init program (started at boot, or later with
//! `run sh.elf`). Prints a one-line greeting, then reads a line from stdin one byte at a
//! time (echoing it itself, like the kernel shell) and runs it:
//!
//! - builtins (`exit`, `echo`, `help`, `pid`, `cd`, `pwd`, `exec`, `jobs`, `fg`, `bg`), or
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
//! Job control: the shell is its own process group and the console foreground
//! group while it reads. Each foreground line gets a NEW group (the first
//! stage's `spawn` carries `SPAWN_PGID_NEW_FG`, later stages join its
//! pid), so Ctrl-C/Ctrl-Z reach exactly that job and the kernel's tty never
//! lets a background reader steal input (SIGTTIN stops it). The shell waits
//! for all stages (any-child `wait`, so neither end of a pipe has to exit
//! first) with `WUNTRACED`: Ctrl-Z prints `[N] stopped <cmd>` and leaves a job
//! in the table, `fg [N]` continues it in the foreground (`tcsetpgrp` +
//! SIGCONT) and `bg [N]` in the background. After every wait the shell takes
//! the tty back (allowed because the target is its own group). It ignores
//! SIGINT/SIGTSTP/SIGTTIN/SIGTTOU: at the prompt Ctrl-C then falls back to
//! the kernel's ETX, which `read_line` renders as `^C` and a fresh prompt.
//!
//! A line ending in `&` runs in the background: the stages are spawned in
//! their own group (`SPAWN_PGID_NEW`), not waited for, and the shell prints
//! `[N] <pid>` (the last stage's pid) and prompts again. Before each prompt it
//! reaps finished jobs with `WNOHANG|WUNTRACED|WCONTINUED` and prints `[N] done
//! (status S)` (S = the last stage's status) or `[N] stopped <cmd>`; `jobs`
//! lists `[N] <pid> running|stopped <command>`. `kill [-SIG] <pid>` is the
//! external `kill.elf`. On `exit` the shell SIGKILLs every stopped job (the
//! kernel would also kill a stopped group orphaned by the exit; this makes it
//! visible) and prints one `sh: killing stopped job [N]` line per job.
//!
//! Script mode (`sh <file>`) runs a file through a 1 KiB reader on an fd >= 3.
//! Ctrl-C during a script interrupts only the current foreground child (each
//! line is its own group), so the script continues with the next line; a
//! background job started by the script outlives it at EOF, exactly as with an
//! interactive shell.
//!
//! No allocator: every buffer is a fixed array on the stack.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{
    arg, chdir, close, dup, dup2, exec, exit, getcwd, getpid, kill_group, open_cstr, pipe_flags,
    puts, read, set_cloexec, setpgid, sig_default, sig_ignore, spawn_flags, stat, tcgetpgrp,
    tcsetpgrp, tcsets, wait_flags, wifcontinued, wifstopped, write, write_all, Line, Stat, Termios,
    CWD_MAX, KIND_FILE, MAX_ARGC, O_APPEND, O_CLOEXEC, O_CREAT, O_RDONLY, O_TRUNC, O_WRONLY,
    SIGCONT, SIGINT, SIGKILL, SIGTSTP, SIGTTIN, SIGTTOU, SPAWN_PGID_NEW, SPAWN_PGID_NEW_FG,
    STDIN_FILENO, STDOUT_FILENO, WCONTINUED, WNOHANG, WUNTRACED,
};

/// Longest input line. The kernel editor accepts 1024 bytes; sh keeps its own
/// 256-byte command limit and consumes (but does not store) the rest.
const MAX_LINE: usize = 256;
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

const HELP: &str = "builtins: exit [code], echo <args...>, help, pid, cd [dir], pwd, exec <cmd> [args...], jobs, fg [N], bg [N]\n\
a command word runs <word>.elf from / or /bin (a word with / is a path; .elf is added when missing)\n\
cmd1 | cmd2 ..., < file, > file, >> file work for programs; builtins honour > and >>\n\
a trailing & runs the command in the background ([N] <pid>; jobs, fg [N], bg [N]); Ctrl-Z stops the foreground job; kill [-SIG] <pid> signals a process\n";

/// Result of `read_line`.
enum Input {
    /// A complete line of this length is in the buffer.
    Line(usize),
    /// Ctrl-C (0x03) arrived: the partial line was discarded.
    Interrupted,
    /// stdin failed or reached EOF.
    Eof,
}

/// Read one line into `buf`. The kernel console is in cooked mode by default:
/// it echoes the typed bytes, handles erase/kill/EOF and prints `^C` when an
/// ignored SIGINT falls back to ETX. The shell only collects the bytes and
/// prints none of them itself.
///
/// `read(0, 1 byte)` returns as soon as one byte is queued, so the 256-byte
/// line cap and the Ctrl-C/newline paths still work one byte at a time.
///
/// A VEOF on a partial line returns those bytes without a newline; like a
/// POSIX shell, this loop keeps collecting until Enter (or Ctrl-C).
fn read_line(buf: &mut [u8; LINE_BUF]) -> Input {
    let mut len = 0;
    let mut one = [0u8; 1];
    loop {
        if read(STDIN_FILENO, &mut one) <= 0 {
            return Input::Eof;
        }
        let b = one[0];
        match b {
            0x03 => return Input::Interrupted,
            b'\n' => return Input::Line(len),
            0x08 | 0x7f => {
                len = len.saturating_sub(1);
            }
            0x20..=0x7e if len < MAX_LINE => {
                buf[len] = b;
                len += 1;
            }
            _ => {}
        }
    }
}

/// Restore the console's cooked default when the shell takes the tty back. A
/// foreground job that changed (or was killed while changing) termios must
/// not leave the shell with echo off or raw input. Full-screen children also
/// hide the hardware cursor; show it again so a `kill -9` cannot leave it
/// hidden for the shell.
fn restore_tty() {
    let _ = tcsets(STDIN_FILENO, &Termios::new());
    puts("\x1b[?25h");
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
fn spawn_word(word: &CStr, argv: &[&CStr], pgid: u64) -> i64 {
    let mut path = [0u8; PATH_BUF];
    let Some(n) = find_cmd(word.to_bytes(), &mut path) else {
        return -1;
    };
    // SAFETY: `find_cmd` wrote a NUL at `path[n]` and words hold no other NUL.
    let path = unsafe { CStr::from_bytes_with_nul_unchecked(&path[..=n]) };
    spawn_flags(path, argv, pgid)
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
            sh_quit(0);
        }
        match parse_u64(argv[1].to_bytes()) {
            Some(code) if argc == 2 => sh_quit(code),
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
            // The new image takes over the terminal (the shell is foreground
            // at the prompt and keeps its pid); restore the default stop and
            // interrupt dispositions, which the shell ignores.
            sig_default(SIGINT);
            sig_default(SIGTSTP);
            sig_default(SIGTTIN);
            sig_default(SIGTTOU);
            exec(p, &argv[1..]);
            // `exec` returns only on failure: the shell must keep ignoring
            // the terminal signals, or the next Ctrl-C would kill it.
            let _ = sig_ignore(SIGINT);
            let _ = sig_ignore(SIGTSTP);
            let _ = sig_ignore(SIGTTIN);
            let _ = sig_ignore(SIGTTOU);
        }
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
                    .str(if j.stopped { " stopped " } else { " running " })
                    .bytes(&j.name[..j.name_len])
                    .str("\n")
                    .flush();
            }
            i += 1;
        }
    } else if cmd == b"fg" {
        run_fg(argv);
    } else if cmd == b"bg" {
        run_bg(argv);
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
        || cmd == b"bg"
}

/// Most background jobs.
const MAX_JOBS: usize = 8;
/// Longest command name kept for `jobs`.
const NAME_MAX: usize = 15;

/// A job: the stages of one command line, their process group and whether a
/// stop signal is outstanding (`stopped`; cleared by `fg`/`bg`/SIGCONT).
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
    /// Process group of the job (the first stage's pid).
    pgid: u64,
    /// At least one live stage is stopped; `jobs` prints `stopped`.
    stopped: bool,
    /// The current stop event was already printed (a stop consumed by a
    /// foreground `wait` is printed by the next `reap_jobs` prompt).
    stop_printed: bool,
    name: [u8; NAME_MAX],
    name_len: usize,
}

const NO_JOB: Job = Job {
    used: false,
    n: 0,
    pids: [0; MAX_STAGES],
    done: [false; MAX_STAGES],
    status: 0,
    pgid: 0,
    stopped: false,
    stop_printed: false,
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

/// `pid` (just reported stopped by `wait`) belongs to a job: mark that job
/// stopped. True when a job has this pid.
fn job_note_stop(pid: u64) -> bool {
    let mut i = 0;
    while i < MAX_JOBS {
        let j = &mut jobs()[i];
        if j.used {
            let mut k = 0;
            while k < j.n {
                if j.pids[k] == pid && !j.done[k] {
                    j.stopped = true;
                    j.stop_printed = false;
                    return true;
                }
                k += 1;
            }
        }
        i += 1;
    }
    false
}

/// Poll every job with `WNOHANG|WUNTRACED|WCONTINUED`; print `[N] done
/// (status S)` for the ones that finished, `[N] stopped <cmd>` once when a job
/// stops (SIGTTIN on a background reader, Ctrl-Z), and free finished slots.
/// `WCONTINUED` clears a stale stop flag on an external SIGCONT; a job whose
/// stages all finished while stopped is marked done regardless (a stopped job
/// can be killed without `bg`/`fg`, so `stopped` must not pin the slot).
/// Called before each prompt.
fn reap_jobs() {
    let mut i = 0;
    while i < MAX_JOBS {
        if jobs()[i].used {
            let mut k = 0;
            while k < jobs()[i].n {
                let (pid, done) = (jobs()[i].pids[k], jobs()[i].done[k]);
                if !done {
                    let mut st = 0u64;
                    let r = wait_flags(pid, Some(&mut st), WNOHANG | WUNTRACED | WCONTINUED);
                    if r == pid as i64 {
                        if wifstopped(st) {
                            // The stop notice is emitted after the per-stage
                            // scan: a foreground `wait` may already have
                            // consumed this event (stop_printed stays false).
                            jobs()[i].stopped = true;
                        } else if wifcontinued(st) {
                            jobs()[i].stopped = false;
                        } else {
                            job_note(pid, st);
                        }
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
            // A job can stop, then die (SIGKILL or an external SIGCONT+exit)
            // without fg/bg ever clearing `stopped`: all stages done wins.
            if jobs()[i].used && job_finished(&jobs()[i]) {
                jobs()[i].stopped = false;
            }
            if jobs()[i].used && jobs()[i].stopped && !jobs()[i].stop_printed {
                print_stopped(i);
            }
            if jobs()[i].used && !jobs()[i].stopped && job_finished(&jobs()[i]) {
                let number = i as u64 + 1;
                let status = jobs()[i].status;
                add_status(
                    Line::new().str("[").num(number).str("] done (status "),
                    status,
                )
                .str(")\n")
                .flush();
                jobs()[i] = NO_JOB;
            }
        }
        i += 1;
    }
}
/// Register a job (all stages running) in group `pgid`; its number is the
/// lowest free one. `None` when the table is full.
fn add_job(pids: &[u64], pgid: u64, name: &[u8]) -> Option<usize> {
    add_job_at(pids, &[false; MAX_STAGES], pgid, name)
}

/// `add_job` with already-reaped stages marked (`done`), for a foreground job
/// that stopped after some stages had exited.
fn add_job_at(pids: &[u64], done: &[bool; MAX_STAGES], pgid: u64, name: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < MAX_JOBS {
        if !jobs()[i].used {
            let j = &mut jobs()[i];
            *j = NO_JOB;
            j.used = true;
            j.n = pids.len();
            j.pgid = pgid;
            let mut k = 0;
            while k < pids.len() {
                j.pids[k] = pids[k];
                j.done[k] = done[k];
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
/// Select the job for `fg [N]`/`bg [N]`: N when given, else the
/// highest-numbered one. Reports errors like the old builtins.
fn select_job(argv: &[&CStr], cmd: &[u8]) -> Option<usize> {
    if argv.len() > 2 {
        report(cmd, "too many arguments\n");
        return None;
    }
    if argv.len() == 2 {
        match parse_u64(argv[1].to_bytes()) {
            Some(n) if n >= 1 && (n as usize) <= MAX_JOBS && jobs()[n as usize - 1].used => {
                Some(n as usize - 1)
            }
            _ => {
                report(cmd, "no such job\n");
                None
            }
        }
    } else {
        let mut idx = MAX_JOBS;
        let mut i = 0;
        while i < MAX_JOBS {
            if jobs()[i].used {
                idx = i;
            }
            i += 1;
        }
        if idx == MAX_JOBS {
            report(cmd, "no current job\n");
            None
        } else {
            Some(idx)
        }
    }
}

/// `[N] stopped <cmd>` for job `idx` (one write, so another process's output
/// cannot land inside the line).
fn print_stopped(idx: usize) {
    let number = idx as u64 + 1;
    let j = &jobs()[idx];
    let mut line = Line::new();
    line.str("[")
        .num(number)
        .str("] stopped ")
        .bytes(&j.name[..j.name_len])
        .str("\n");
    line.flush();
    jobs()[idx].stop_printed = true;
}

/// `sh: <cmd>: exited with status N` for a finished job (non-zero only).
fn print_job_exit(idx: usize) {
    let (status, name_len) = (jobs()[idx].status, jobs()[idx].name_len);
    if status != 0 {
        write(STDOUT_FILENO, b"sh: ");
        write(STDOUT_FILENO, &jobs()[idx].name[..name_len]);
        add_status(Line::new().str(": exited with status "), status)
            .str("\n")
            .flush();
    }
}

/// `fg [N]`: give job N the terminal, continue its group and wait for it. A
/// job stopped again is reported and kept; a finished one prints its non-zero
/// status. The shell always takes the terminal back; it ignores SIGTTOU (as
/// real shells do), so the kernel's foreground-group rule lets it through.
fn run_fg(argv: &[&CStr]) {
    let Some(idx) = select_job(argv, b"fg") else {
        return;
    };
    let pgid = jobs()[idx].pgid;
    if tcsetpgrp(STDIN_FILENO, pgid) < 0 {
        report(b"fg", "cannot take the terminal\n");
        return;
    }
    jobs()[idx].stopped = false;
    kill_group(pgid, SIGCONT);
    // Announce the job after the hand-over (bash does the same): tests and a
    // person at the console can see exactly when the job owns the tty.
    let name_len = jobs()[idx].name_len;
    Line::new()
        .str("fg: ")
        .bytes(&jobs()[idx].name[..name_len])
        .str("\n")
        .flush();
    loop {
        let mut st = 0u64;
        let r = wait_flags(0, Some(&mut st), WUNTRACED);
        if r < 0 {
            break;
        }
        if wifstopped(st) {
            job_note_stop(r as u64);
            if jobs()[idx].stopped {
                print_stopped(idx);
                tcsetpgrp(STDIN_FILENO, getpid() as u64);
                // A stopped job keeps its termios for the next `fg`.
                return;
            }
            continue;
        }
        if wifcontinued(st) {
            continue;
        }
        job_note(r as u64, st);
        if job_finished(&jobs()[idx]) {
            break;
        }
    }
    tcsetpgrp(STDIN_FILENO, getpid() as u64);
    if jobs()[idx].stopped {
        return;
    }
    restore_tty();
    if !job_finished(&jobs()[idx]) {
        report(b"fg", "wait failed, the job is still running\n");
        return;
    }
    print_job_exit(idx);
    jobs()[idx] = NO_JOB;
}

/// `bg [N]`: continue job N's group in the background; the shell keeps the
/// terminal. Quiet on success (like a resumed job), reports unknown jobs.
fn run_bg(argv: &[&CStr]) {
    let Some(idx) = select_job(argv, b"bg") else {
        return;
    };
    let pgid = jobs()[idx].pgid;
    if kill_group(pgid, SIGCONT) < 0 {
        report(b"bg", "no such job\n");
        return;
    }
    jobs()[idx].stopped = false;
}

/// Exit the shell: print and SIGKILL every stopped job (the kernel also kills
/// a stopped group orphaned by the exit; this makes it visible), leave running
/// background jobs alone, then exit.
fn sh_quit(code: u64) -> ! {
    let mut i = 0;
    while i < MAX_JOBS {
        if jobs()[i].used && jobs()[i].stopped {
            let number = i as u64 + 1;
            Line::new()
                .str("sh: killing stopped job [")
                .num(number)
                .str("]\n")
                .flush();
            kill_group(jobs()[i].pgid, SIGKILL);
            jobs()[i] = NO_JOB;
        }
        i += 1;
    }
    exit(code)
}

/// Wait for a foreground line: `pids[..n]` (already foreground, one group).
/// Marks exited stages in `done`, stores the last stage's status in `last` and
/// returns true when the line STOPPED (SIGTSTP/SIGTTIN/SIGTTOU), false when
/// every stage exited (or the wait failed).
fn wait_line(pids: &[u64], n: usize, done: &mut [bool; MAX_STAGES], last: &mut u64) -> bool {
    let mut got = 0usize;
    while got < n {
        let mut st = 0u64;
        let r = wait_flags(0, Some(&mut st), WUNTRACED);
        if r < 0 {
            break;
        }
        if wifstopped(st) {
            if job_note_stop(r as u64) {
                continue; // a background job stopped; this line goes on
            }
            return true;
        }
        if wifcontinued(st) {
            continue;
        }
        if job_note(r as u64, st) {
            continue;
        }
        let mut k = 0;
        while k < n {
            if pids[k] == r as u64 && !done[k] {
                done[k] = true;
                got += 1;
            }
            k += 1;
        }
        if r as u64 == pids[n - 1] {
            *last = st;
        }
    }
    false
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
        // Stage 0 starts the job's process group (and makes it foreground
        // atomically for a foreground line); later stages join that group
        // (plain pgid values; the sentinels are above every pid).
        let pgid = if s == 0 {
            if background {
                SPAWN_PGID_NEW
            } else {
                SPAWN_PGID_NEW_FG
            }
        } else {
            pids[0]
        };
        let pid = spawn_word(argv[s][0], &argv[s][..p.len[s]], pgid);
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
        // Abort: kill what already runs (the whole job group), reap it.
        if spawned > 0 {
            kill_group(pids[0], SIGKILL);
        }
        let mut done = [false; MAX_STAGES];
        let mut last = 0u64;
        wait_line(&pids[..spawned], spawned, &mut done, &mut last);
        if !background {
            tcsetpgrp(STDIN_FILENO, getpid() as u64);
            restore_tty();
        }
        return;
    }
    if background {
        // Its own group, not waited for; the prompt reaper reports events.
        if let Some(i) = add_job(&pids[..spawned], pids[0], argv[0][0].to_bytes()) {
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
    let mut done = [false; MAX_STAGES];
    let mut status = 0u64;
    let stopped = wait_line(&pids[..spawned], spawned, &mut done, &mut status);
    // Take the terminal back (the job group is foreground until now). The
    // shell ignores SIGTTOU, so the kernel's rule lets this through even
    // while a stopped job still owns the foreground.
    tcsetpgrp(STDIN_FILENO, getpid() as u64);
    if stopped {
        if let Some(i) = add_job_at(&pids[..spawned], &done, pids[0], argv[0][0].to_bytes()) {
            jobs()[i].stopped = true;
            print_stopped(i);
        } else {
            // No table slot: never leave a stopped job unreachable. Kill the
            // group and reap it; A1 terminates the stopped stages themselves.
            puts("sh: too many jobs, killing stopped job\n");
            kill_group(pids[0], SIGKILL);
            wait_line(&pids[..spawned], spawned, &mut done, &mut status);
        }
        return;
    }
    // Only a finished job gives the shell its cooked default back; a stopped
    // job keeps the mode it set for the next fg.
    restore_tty();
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
    // Job control: the shell owns its process group and, when it owns the
    // console, the foreground group. It handles Ctrl-C itself through the
    // kernel's ETX fallback (it ignores SIGINT, so the tty queues 0x03) and
    // ignores the terminal-stop signals the way real shells do; children get
    // fresh default dispositions (`spawn`).
    let me = getpid() as u64;
    let _ = sig_ignore(SIGINT);
    let _ = sig_ignore(SIGTSTP);
    let _ = sig_ignore(SIGTTIN);
    let _ = sig_ignore(SIGTTOU);
    let _ = setpgid(0, 0);
    let fg = tcgetpgrp(STDIN_FILENO);
    if fg == 0 || fg == me as i64 {
        let _ = tcsetpgrp(STDIN_FILENO, me);
    }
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
        reap_jobs();
        let len = match script.as_mut() {
            Some(sc) => match sc.next_visible_line(&mut buf) {
                Some(n) => n,
                None => {
                    // EOF ends the script with status 0. `exit` is a builtin
                    // and terminates before this point, so it prints no done
                    // marker.
                    script_done(sc.path);
                    sh_quit(0)
                }
            },
            None => {
                puts("$ ");
                match read_line(&mut buf) {
                    Input::Line(len) => len,
                    Input::Interrupted => continue,
                    Input::Eof => sh_quit(0),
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
            puts("sh: too many words (max 40)\n");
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
