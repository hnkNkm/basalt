//! User-space shell: the kernel's init program (started at boot, or later with
//! `run sh.elf`). Prints a one-line greeting, then reads a line from stdin one byte at a
//! time (echoing it itself, like the kernel shell) and runs it:
//!
//! - builtins (`exit`, `echo`, `clear`, `help`, `pid`, `cd`, `pwd`, `exec`, `jobs`, `fg`, `bg`,
//!   `history`, `true`, `false`, `break`, `continue`), or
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
//! A line is a list of pipelines (`;`, `&&`, `||`; a trailing `&` backgrounds
//! the preceding pipeline). Each pipeline has up to 4 stages separated by `|`,
//! with `<` (stdin of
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
//! Language: single quotes are literal; double quotes expand `$NAME`/
//! `${NAME}`/`$?` and accept backslash escapes for `$`, `"` and `\`;
//! outside quotes backslash escapes the next byte. `NAME=value` assigns a
//! shell-only variable (variables are not exported; `exec` has no env block),
//! undefined variables are empty, and an empty command/redirection target is
//! an error. An assignment-only line preserves `$?`; overlong unbraced names
//! and empty/invalid `${...}` names are errors. A 16-item list ending in `;`
//! or `&` is accepted without a phantom trailing item. Unquoted `*`/`?` expand in every path component with the same
//! mount-aware case rule as the VFS (FAT ASCII case-insensitive; `/tmp`,
//! `/proc`, `/dev` exact); quoted pattern characters are literal. A 32-line
//! history ring records executed non-empty lines (a line consisting solely of
//! `history` is not recorded); `history`, `!!` and `!N` work outside quotes.
//! Arrow keys/raw line editing are not part of this shell yet (the kernel
//! cooked editor handles Backspace/erase/kill/EOF).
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
//! Control structures: `if cmd; then cmds; [elif cmd; then cmds;]* [else cmds;] fi`,
//! `for NAME in [WORDS...]; do cmds; done`, `while cmds; do cmds; done`,
//! `until cmds; do cmds; done`, and the loop builtins `break [N]` /
//! `continue [N]` (outside a loop they print `sh: break: not in a loop` /
//! `sh: continue: not in a loop` and return 1). Keywords are recognized only
//! at command position outside quotes; nested loops are supported and N is
//! clamped to the current loop depth. Loops/bodies run in the current shell,
//! so variable assignments and `cd` persist. Newlines and `;` both separate
//! commands (`then`/`do` may be on the same line after `;` or the next line).
//! Blocks continue over multiple lines: script mode reads until the block
//! closes (still echoing each visible line as `$ line`), interactive mode
//! prompts with `>> ` for continuation lines (distinct from the kernel
//! shell's `> ` prompt). Unclosed blocks at EOF or
//! unexpected keywords print `sh: syntax error` (script EOF exits nonzero
//! after the done marker); a bad input line sets `$?` to 1 and the shell or
//! script continues with the next input.
//!
//! Comments: outside quotes `#` starts a comment to end of line when it is at
//! the start of a word (start of line, after whitespace, or after an unquoted
//! operator); `foo#bar`, `'#'` and a backslash-escaped `#` are literal.
//! Script mode still skips whole comment-only lines without echoing them.
//!
//! Wave 5 additions:
//! - `test EXPR...` / `[ EXPR... ]` builtin. Expressions support the string
//!   operators `-z`, `-n`, `=`, `!=`, integer operators `-eq`, `-ne`, `-lt`,
//!   `-le`, `-gt`, `-ge` (signed i64 with optional +/-), file operators `-e`,
//!   `-f`, `-d`, `-s` (via `stat`), negation `!`, `-a` (AND), `-o` (OR), and
//!   grouping `(`...`)`. Precedence is `!` > `-a` > `-o`; both sides of
//!   `-a`/`-o` are evaluated (no short-circuit). A single argument is true
//!   iff non-empty; zero arguments is false (status 1). Status is 0 true, 1
//!   false, 2 usage/syntax/invalid number with `sh: test: ...` messages.
//! - Arithmetic expansion `$(( ... ))` in unquoted and double-quoted text
//!   (never single quotes). It parses nested parentheses, whitespace, decimal
//!   literals, shell variable names (unset/empty -> 0; non-decimal -> error),
//!   unary `+ - !`, binary `* / % + -`, `<< >>`, `< <= > >= == !=`, `& ^ |`,
//!   and `&& ||` (results 0/1). Precedence is C-like (`||`, `&&`, `|`, `^`,
//!   `&`, equality, relational, shifts, additive, multiplicative, unary).
//!   All arithmetic is wrapping 64-bit signed; `/` and `%` by zero are
//!   errors; literal accumulation and shift counts use wrapping semantics
//!   (shift counts are masked to 6 bits by Rust's `wrapping_shl`/`shr`).
//!   Errors print `sh: arithmetic: ...`, set `$?` to 1, and do not run the
//!   command or assignment. Expansion yields signed decimal text.
//! - Functions `name() { commands; }` (one or more lines; `name` is
//!   `[A-Za-z_][A-Za-z0-9_]*`, up to 32 bytes). The table holds 8 functions,
//!   each body up to 512 bytes (static `.bss`, no heap). Function bodies are
//!   stored as raw shell text and parsed/executed with the same compound,
//!   pipeline, redirection, control, `test` and arithmetic syntax; a function
//!   call runs in the current shell so variables and `cd` persist. Positional
//!   parameters `$1`..`$9`, `$#` and `$0` (function name inside a function,
//!   `sh` at top level; braced single-digit/`#` forms also accepted) are
//!   saved/restored on a bounded stack (8 recursion levels, each argument up
//!   to 128 bytes; `$#` is the total argument count, extra arguments beyond
//!   9 are counted but not addressable). `return [N]` returns from the current
//!   function (default: previous `$?`; outside a function: `sh: return: not in
//!   a function`, status 1). Function names are valid identifiers; at command
//!   lookup, control keywords/function definitions are handled first, special
//!   builtins (`exit`, `exec`, `return`, `break`, `continue`) are never
//!   overridden, and user-defined functions take precedence over regular
//!   builtins and external commands. Like builtins, functions cannot be
//!   pipeline stages and background `&` executes them in the current shell.
//!   Recursion deeper than 8 prints `sh: too deeply nested` and returns 1.
//!
//! Limits (fixed buffers, no allocator): 256 bytes per physical input line
//! (existing limit), 2048 bytes total for one multi-line compound command,
//! 512 raw tokens in a compound command, 8 nested control constructs, 64
//! expanded words per simple command or `for` word list, 4 pipeline stages,
//! and 16 list items on a single-line simple command. Exceeding a buffer
//! prints `sh: command too long` / `sh: too many tokens` / `sh: too many
//! words` and returns 1.
//!
//! The job table has 16 entries; MAX_PROCS=16 still caps live stages at 15
//! beside the shell. No allocator: buffers are fixed arrays on the stack, and
//! variables/history/jobs/functions/positional frames live in statics.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::path::Path;
use ulib::{
    arg, chdir, close, dup, dup2, env_dump, env_set, exec, exit, fork, getcwd, getdents, getpid,
    kill, kill_group, open_cstr, pipe_flags, puts, read, set_cloexec, setpgid, sig_default,
    sig_ignore, sigaction, sleep_ms, spawn_flags, stat, tcgetpgrp, tcsetpgrp, tcsets, tiocgkana,
    tiocskana, utf8_unit_len, wait_flags, wifcontinued, wifstopped, write_all, DirEnt, Line, Stat,
    Termios, CWD_MAX, ENV_MAX, ENV_NAME_MAX, ENV_VALUE_MAX, KIND_DIR, KIND_FILE, MAX_ARGC, MAX_FDS,
    NSIG, O_APPEND, O_CLOEXEC, O_CREAT, O_RDONLY, O_TRUNC, O_WRONLY, SIGALRM, SIGCHLD, SIGCONT,
    SIGINT, SIGKILL, SIGPIPE, SIGQUIT, SIGTERM, SIGTSTP, SIGTTIN, SIGTTOU, SIGUSR1, SIG_HUP,
    SPAWN_PGID_NEW, SPAWN_PGID_NEW_FG, STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO, WCONTINUED,
    WNOHANG, WUNTRACED,
};

/// Longest input line. The kernel editor accepts 1024 bytes; sh keeps its own
/// 256-byte command limit and consumes (but does not store) the rest.
const MAX_LINE: usize = 256;
/// Maximum total bytes in one multi-line compound command (including the
/// newlines inserted between physical lines).
const MAX_CMD: usize = 2048;
/// Raw token storage size for a compound command.
const CMD_BUF: usize = MAX_CMD + 1;
/// Maximum raw tokens (words/operators/keywords) in one compound command.
const MAX_RTOK: usize = 512;
/// Maximum nested `if`/`for`/`while`/`until` constructs.
const MAX_NESTING: u8 = 8;
/// `MAX_LINE` + NUL for the last word.
const LINE_BUF: usize = MAX_LINE + 1;
/// Expanded history line buffer.
const HIST_BUF: usize = 1024;
/// Most tokens (words and operators) in one command.
const MAX_TOK: usize = 64;
/// NUL-terminated token storage for one command.
const TOK_BUF: usize = 4096;
/// Longest expanded word (also the command-substitution output budget).
const WORD_BUF: usize = 2048;
/// Command-substitution output budget in bytes.
const SUBST_MAX: usize = WORD_BUF;
/// Maximum nested command substitutions (including the outermost).
const MAX_SUBST_DEPTH: u8 = 2;
/// Most list items (`;`/`&&`/`||`/`&`) on a line.
const MAX_LIST: usize = 16;
/// Maximum ordered redirection operators in one parsed command line.
const MAX_REDIRS: usize = 16;
/// Maximum nested `source`/`.` files.
const SOURCE_MAX: u8 = 4;
/// Shell functions and their fixed-size static storage.
const MAX_FUNCS: usize = 8;
const FUNC_NAME_MAX: usize = 32;
const FUNC_BODY_MAX: usize = 512;
/// Maximum active function recursion depth (also positional-frame depth).
const MAX_FUNC_DEPTH: u8 = 8;
/// Positional parameters `$1`..`$9`; longest stored argument value.
const POS_MAX: usize = 9;
const POS_ARG_MAX: usize = 128;
/// Maximum `test` expression nesting (parentheses/negations).
const MAX_TEST_DEPTH: u8 = 16;
/// Shell variables (not exported; the kernel has no exec environment).
const VAR_MAX: usize = 32;
const VAR_NAME_MAX: usize = 32;
const VAR_VALUE_MAX: usize = 256;
/// Executed-line history ring and line buffer.
const HIST_MAX: usize = 32;
/// Most pipeline stages.
const MAX_STAGES: usize = 4;
/// Path buffer for command lookup: `/bin/` + a `MAX_LINE`-byte word + `.elf`
/// + NUL.
const PATH_BUF: usize = MAX_LINE + 16;
/// Directories searched for a command word without `/`, in order.
const SEARCH_DIRS: [&[u8]; 2] = [b"/", b"/bin/"];
/// Top-level positional parameters (`$1`.. of the script, `sh -c` or the
/// interactive shell) and `$0` at depth 0. Function and source frames live
/// on their own stacks; this one is the fallback `pos_value_to` reads.
static mut BASE_POS: PosFrame = NO_POS;

#[allow(clippy::deref_addrof)]
fn base_pos() -> &'static mut PosFrame {
    // SAFETY: single-threaded shell state.
    unsafe { &mut *(&raw mut BASE_POS) }
}

/// Positional frames pushed by `source FILE ARGS...` (the current frame is
/// saved and restored around the sourced text, like a function call).
static mut SOURCE_POS: [PosFrame; SOURCE_MAX as usize] = [NO_POS; SOURCE_MAX as usize];

#[allow(clippy::deref_addrof)]
fn source_pos() -> &'static mut [PosFrame; SOURCE_MAX as usize] {
    // SAFETY: single-threaded shell state.
    unsafe { &mut *(&raw mut SOURCE_POS) }
}

/// The active positional frame: the innermost function frame, else the
/// innermost source frame, else the top-level `BASE_POS`.
fn cur_pos() -> &'static mut PosFrame {
    let d = func_depth();
    if d > 0 {
        &mut pos_stack()[(d - 1) as usize]
    } else if source_depth() > 0 {
        &mut source_pos()[(source_depth() - 1) as usize]
    } else {
        base_pos()
    }
}

/// `local` saves: one slot per `local` declaration in the active function
/// frame. `run_function` restores and clears the frame's slots on every exit
/// path.
const MAX_LOCALS_FRAME: usize = 4;

#[derive(Clone, Copy)]
struct LocalSave {
    used: bool,
    had: bool,
    name_len: u8,
    name: [u8; VAR_NAME_MAX],
    value_len: u16,
    value: [u8; VAR_VALUE_MAX],
}

const NO_LOCAL: LocalSave = LocalSave {
    used: false,
    had: false,
    name_len: 0,
    name: [0; VAR_NAME_MAX],
    value_len: 0,
    value: [0; VAR_VALUE_MAX],
};

static mut LOCALS: [[LocalSave; MAX_LOCALS_FRAME]; MAX_FUNC_DEPTH as usize] =
    [[NO_LOCAL; MAX_LOCALS_FRAME]; MAX_FUNC_DEPTH as usize];
/// `trap` table: one pending command per signal. The handler marks the
/// signal pending; `run_trap_cmd` executes the text at the next command
/// boundary (or at once when already at a safe point).
#[derive(Clone, Copy)]
struct Trap {
    armed: bool,
    /// Command text (NUL-free shell text).
    cmd_len: u16,
    cmd: [u8; 256],
}

const NO_TRAP: Trap = Trap {
    armed: false,
    cmd_len: 0,
    cmd: [0; 256],
};

static mut TRAPS: [Trap; NSIG] = [NO_TRAP; NSIG];
/// Signals marked by a handler since the last drain (bit per signal number).
static mut TRAP_PENDING: u32 = 0;
/// `set -e`: exit on a nonzero simple-command status.
static mut SET_E: bool = false;
/// `set -x`: print every executed command to stderr.
static mut SET_X: bool = false;
/// `set -u`: an undefined variable expansion is an error.
static mut SET_U: bool = false;

#[allow(clippy::deref_addrof)] // static-mut accessor uses &raw, never a plain reference
fn traps() -> &'static mut [Trap; NSIG] {
    // SAFETY: single-threaded shell state.
    unsafe { &mut *(&raw mut TRAPS) }
}

fn trap_pending() -> u32 {
    unsafe { core::ptr::read(&raw const TRAP_PENDING) }
}

fn set_trap_pending(bits: u32) {
    unsafe { core::ptr::write(&raw mut TRAP_PENDING, bits) };
}

fn set_e() -> bool {
    unsafe { core::ptr::read(&raw const SET_E) }
}

fn set_x() -> bool {
    unsafe { core::ptr::read(&raw const SET_X) }
}

fn set_u() -> bool {
    unsafe { core::ptr::read(&raw const SET_U) }
}

fn set_flag_e(on: bool) {
    unsafe { core::ptr::write(&raw mut SET_E, on) };
}

fn set_flag_x(on: bool) {
    unsafe { core::ptr::write(&raw mut SET_X, on) };
}

fn set_flag_u(on: bool) {
    unsafe { core::ptr::write(&raw mut SET_U, on) };
}

/// Signal from a `-N`/`-NAME`/`-SIGNAME` argument (without the dash), like
/// `kill.elf`'s parser.
fn parse_kill_sig(a: &[u8]) -> Option<u64> {
    if a.is_empty() {
        return None;
    }
    if a.iter().all(|c| c.is_ascii_digit()) {
        let mut v = 0u64;
        for &c in a {
            v = v.saturating_mul(10).saturating_add((c - b'0') as u64);
        }
        return Some(v);
    }
    let name = a.strip_prefix(b"SIG").unwrap_or(a);
    match name {
        b"HUP" => Some(SIG_HUP),
        b"INT" => Some(SIGINT),
        b"QUIT" => Some(SIGQUIT),
        b"KILL" => Some(SIGKILL),
        b"USR1" => Some(SIGUSR1),
        b"PIPE" => Some(SIGPIPE),
        b"ALRM" => Some(SIGALRM),
        b"TERM" => Some(SIGTERM),
        b"CHLD" => Some(SIGCHLD),
        b"CONT" => Some(SIGCONT),
        b"TSTP" => Some(SIGTSTP),
        b"TTIN" => Some(SIGTTIN),
        b"TTOU" => Some(SIGTTOU),
        _ => None,
    }
}

/// The job form: `kill [-SIG] %N|%% ...` resolves each target to a job's
/// process group and signals it. Returns the last error status (0 = all
/// delivered).
fn run_kill_jobs(args: &[&CStr]) -> u64 {
    // The first argument may be `-SIG`.
    let mut i = 0usize;
    let mut sig = SIGKILL;
    if i < args.len() {
        let a = args[i].to_bytes();
        if a.len() >= 2 && a[0] == b'-' {
            match parse_kill_sig(&a[1..]) {
                Some(s) => {
                    sig = s;
                    i += 1;
                }
                None => {
                    report_arg(b"kill", a, "bad signal\n");
                    return 1;
                }
            }
        }
    }
    if i >= args.len() {
        err_puts("usage: kill [-SIG] PID|%N|%%...\n");
        return 2;
    }
    let mut ret = 0u64;
    while i < args.len() {
        let t = args[i].to_bytes();
        if t == b"%%" {
            match select_current_job() {
                Some(idx) => {
                    if kill_group(jobs()[idx].pgid, sig) < 0 {
                        report_arg(b"kill", t, "no such job\n");
                        ret = 1;
                    }
                }
                None => {
                    report_arg(b"kill", t, "no such job\n");
                    ret = 1;
                }
            }
        } else if t.len() >= 2 && t[0] == b'%' {
            match parse_u64(&t[1..]) {
                Some(n) => {
                    if n == 0
                        || n as usize > MAX_JOBS
                        || !jobs()[(n - 1) as usize].used
                        || kill_group(jobs()[(n - 1) as usize].pgid, sig) < 0
                    {
                        report_arg(b"kill", t, "no such job\n");
                        ret = 1;
                    }
                }
                None => {
                    report_arg(b"kill", t, "bad job number\n");
                    ret = 1;
                }
            }
        } else {
            report_arg(b"kill", t, "not a job\n");
            ret = 1;
        }
        i += 1;
    }
    ret
}

/// The highest-numbered used job (the `fg`/`bg` default), or `None`.
fn select_current_job() -> Option<usize> {
    let mut idx: Option<usize> = None;
    let mut i = 0usize;
    while i < MAX_JOBS {
        if jobs()[i].used {
            idx = Some(i);
        }
        i += 1;
    }
    idx
}

/// Signal number a trap name or decimal refers to, or `None`. `EXIT`/`0`
/// maps to the pseudo-signal 0 (handled at shell exit).
fn trap_sig_number(name: &[u8]) -> Option<u64> {
    let n = match name.strip_prefix(b"SIG").unwrap_or(name) {
        b"EXIT" => return Some(0),
        b"HUP" => SIG_HUP,
        b"INT" => SIGINT,
        b"QUIT" => SIGQUIT,
        b"USR1" => SIGUSR1,
        b"ALRM" => SIGALRM,
        b"TERM" => SIGTERM,
        b"CHLD" => SIGCHLD,
        b"PIPE" => SIGPIPE,
        b"TSTP" => SIGTSTP,
        b"TTIN" => SIGTTIN,
        b"TTOU" => SIGTTOU,
        b"CONT" => SIGCONT,
        _ => {
            let mut v = 0u64;
            for &c in name {
                if !c.is_ascii_digit() {
                    return None;
                }
                v = v.saturating_mul(10).saturating_add((c - b'0') as u64);
            }
            return match v {
                0 => Some(0),
                1..=23 => Some(v),
                _ => None,
            };
        }
    };
    Some(n)
}

/// Name shown for a signal number in `trap` listings.
fn trap_sig_name(sig: u64) -> &'static str {
    match sig {
        0 => "EXIT",
        SIG_HUP => "HUP",
        SIGINT => "INT",
        SIGQUIT => "QUIT",
        SIGUSR1 => "USR1",
        SIGALRM => "ALRM",
        SIGTERM => "TERM",
        SIGCHLD => "CHLD",
        SIGPIPE => "PIPE",
        SIGTSTP => "TSTP",
        SIGTTIN => "TTIN",
        SIGTTOU => "TTOU",
        SIGCONT => "CONT",
        _ => "?",
    }
}

extern "C" fn trap_handler(sig: u64) {
    // Handler context: only mark the signal. `drain_traps` (at a command
    // boundary) or `run_pending_traps_now` (when already safe) executes it.
    unsafe {
        core::ptr::write(&raw mut TRAP_PENDING, trap_pending() | (1u32 << sig));
    }
}

/// Run one trap's command text through the line engine with the shell's
/// control state saved and restored (a trap must not disturb the interrupted
/// command's loop/function state). `exit` inside the text still exits.
fn run_trap_cmd(trap: &Trap) {
    let mut body = [0u8; 257];
    let n = trap.cmd_len as usize;
    body[..n].copy_from_slice(&trap.cmd[..n]);
    let saved_loop = loop_depth();
    let saved_kind = control_kind();
    let saved_levels = control_levels();
    let saved_st = status();
    let mut src = LineSource::Mem {
        data: &body[..n],
        pos: 0,
    };
    let _ = run_text_source(&mut src, false, false);
    set_loop_depth(saved_loop);
    set_control(saved_kind, saved_levels);
    set_status(saved_st);
}

/// Drain every pending trap (call at a command boundary). Non-pending
/// signals are skipped; a handler set while draining stays pending for the
/// next boundary.
fn drain_traps() {
    if pipeline_child() || subst_depth() > 0 {
        // A forked child (pipeline stage / substitution) inherited the
        // dispositions; its own exit path handles them. Never touch the
        // parent's state from here.
        return;
    }
    loop {
        let pending = trap_pending();
        if pending == 0 {
            return;
        }
        let mut sig = 0usize;
        while sig < NSIG {
            if pending & (1u32 << sig) != 0 {
                set_trap_pending(pending & !(1u32 << sig));
                let t = traps()[sig];
                if t.armed {
                    run_trap_cmd(&t);
                }
                break; // re-read pending (a nested handler may have set bits)
            }
            sig += 1;
        }
    }
}

#[allow(clippy::deref_addrof)]
fn locals_frame(depth: u8) -> &'static mut [LocalSave; MAX_LOCALS_FRAME] {
    // SAFETY: single-threaded shell state; `depth` is 1..MAX_FUNC_DEPTH
    // (the caller `locals_clear`/`locals_restore`/`local` bound it).
    unsafe {
        &mut *(&raw mut LOCALS)
            .cast::<[LocalSave; MAX_LOCALS_FRAME]>()
            .add(depth as usize)
    }
}

/// Clear a function frame's `local` saves (used on entry and every exit).
fn locals_clear(depth: u8) {
    if depth == 0 {
        return;
    }
    let frame = locals_frame(depth - 1);
    let mut k = 0;
    while k < MAX_LOCALS_FRAME {
        frame[k] = NO_LOCAL;
        k += 1;
    }
}

/// Restore a function frame's `local` saves into the variable table, then
/// clear them. Called by `run_function` on every exit path.
fn locals_restore(depth: u8) {
    if depth == 0 {
        return;
    }
    let frame = locals_frame(depth - 1);
    let mut k = 0;
    while k < MAX_LOCALS_FRAME {
        let save = frame[k];
        if save.used {
            if save.had {
                set_var_local(
                    &save.name[..save.name_len as usize],
                    &save.value[..save.value_len as usize],
                );
            } else {
                if let Some(i) = find_var_idx(&save.name[..save.name_len as usize]) {
                    vars()[i] = NO_VAR;
                }
            }
        }
        k += 1;
    }
    locals_clear(depth);
}

const HELP: &str = "builtins: exit [code], echo <args...>, clear, help, pid, cd [dir], pwd, export NAME[=value], unset NAME, shift [N], exec <cmd> [args...], jobs, fg [N], bg [N], wait [PID...], history, source FILE [ARGS], . FILE, eval [args...], kana [on|off|status], true, false, break [N], continue [N], return [N], test EXPR, [ EXPR ]\n\
quotes: '...' literal, \"...\" with $NAME/${NAME}/$?/$!$0..$9/$#, \\ escapes the next byte (inside double quotes for $, \" and \\)\n\
vars: NAME=value; export NAME[=value] mirrors it to children (SYS_ENV_SET, empty value deletes); unset NAME; $NAME/${NAME}/$?/$!$0..$9/$#; undefined is empty\n\
cmdsub: $(cmd) runs cmd in a forked child, captures stdout (stderr passes through), strips trailing newlines; 2048 B budget, 2 nested levels\n\
arith: $((expr)) i64 wrapping + - * / % << >> < <= > >= == != & ^ | && || !; variables decimal, unset 0\n\
lists: cmd1; cmd2, cmd1 && cmd2, cmd1 || cmd2; a trailing & backgrounds the preceding pipeline; $? is the last status\n\
pipeline/redir: cmd1 | cmd2, <, >, >>, 2>, 2>>, 2>&1, 1>&2, >&N; builtins/functions run in forked pipeline stages (kana is interactive-only); glob * and ? (one UTF-8 unit) use the mount-aware case rule\n\
control: if ... then ... [elif ... then ...] [else ...] fi; for NAME in ...; do ... done; while/until ...; do ... done; case WORD in [ ( ]PAT[|PAT]...) cmds ;; ... esac; break [N]; continue [N]; return [N]\n\
test: -z -n = != -eq -ne -lt -le -gt -ge -e -f -d -s ! -a -o ( ) (precedence ! > -a > -o)\n\
functions: name() { cmds; } (up to 8 functions, 512 B body, recursion 8, $0..$9/$#); functions override regular builtins/external, not special builtins\n\
comments: # starts a comment at the start of an unquoted word; multi-line blocks use >> continuation in interactive mode\n\
kana: kana on makes PS/2 romaji hiragana; Ctrl+Space toggles kana; Tab converts/cycles trailing kana, Enter confirms, BS/Esc cancels\n\
history: 32 executed lines (not history itself); history prints numbers; !! repeats the last, !N runs line N (not in quotes)\n";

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
            // Printable ASCII and UTF-8 bytes (the kernel editor delivers
            // complete lines; multibyte scalars pass through as raw bytes).
            b if ((0x20..=0x7e).contains(&b) || b >= 0x80) && len < MAX_LINE => {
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
    if pipeline_child() {
        return;
    }
    let _ = tcsets(STDIN_FILENO, &Termios::new());
    puts("\x1b[?25h");
}

/// One shell variable. A variable marked `exported` is mirrored into the
/// process environment (`SYS_ENV_SET`), so `spawn`/`exec` children inherit
/// it; a plain assignment stays shell-only.
#[derive(Clone, Copy)]
struct Var {
    used: bool,
    exported: bool,
    name_len: u8,
    name: [u8; VAR_NAME_MAX],
    value_len: u16,
    value: [u8; VAR_VALUE_MAX],
}

const NO_VAR: Var = Var {
    used: false,
    exported: false,
    name_len: 0,
    name: [0; VAR_NAME_MAX],
    value_len: 0,
    value: [0; VAR_VALUE_MAX],
};

static mut VARS: [Var; VAR_MAX] = [NO_VAR; VAR_MAX];
static mut LAST_STATUS: u64 = 0;
/// `$!`: pid of the last background pipeline stage launched.
static mut LAST_BG_PID: u64 = 0;
/// Recorded status of the most recent `$(...)` in the current simple command
/// and whether one ran; assignment-only lines adopt it as their `$?`.
static mut SUBST_STATUS: u64 = 0;
static mut SUBST_SEEN: bool = false;
/// Current command-substitution nesting depth (forked children only).
static mut SUBST_DEPTH: u8 = 0;
/// Active `source`/`.` depth and the function depth at each source entry.
static mut SOURCE_DEPTH: u8 = 0;
static mut SOURCE_FUNCS: [u8; SOURCE_MAX as usize] = [0; SOURCE_MAX as usize];
/// True in a forked child running a builtin/function as a pipeline stage:
/// `exit` there must only terminate that child, never clean up the parent's
/// job table.
static mut PIPELINE_CHILD: bool = false;
/// True inside a command-substitution child: shell diagnostics go to stderr
/// so they are not captured as substitution output (normal shell diagnostics
/// keep their historical stdout destination for compatibility).
static mut DIAG_STDERR: bool = false;

fn pipeline_child() -> bool {
    unsafe { core::ptr::read(&raw const PIPELINE_CHILD) }
}

fn set_pipeline_child() {
    unsafe { core::ptr::write(&raw mut PIPELINE_CHILD, true) };
}
fn diag_stderr() -> bool {
    unsafe { core::ptr::read(&raw const DIAG_STDERR) }
}
fn set_diag_stderr() {
    unsafe { core::ptr::write(&raw mut DIAG_STDERR, true) };
}
fn last_bg_pid() -> u64 {
    unsafe { core::ptr::read(&raw const LAST_BG_PID) }
}
fn set_last_bg_pid(pid: u64) {
    unsafe { core::ptr::write(&raw mut LAST_BG_PID, pid) }
}
fn subst_status() -> u64 {
    unsafe { core::ptr::read(&raw const SUBST_STATUS) }
}
fn subst_seen() -> bool {
    unsafe { core::ptr::read(&raw const SUBST_SEEN) }
}
fn set_subst_status(st: u64) {
    unsafe {
        core::ptr::write(&raw mut SUBST_STATUS, st);
        core::ptr::write(&raw mut SUBST_SEEN, true);
    }
}
fn clear_subst_status() {
    unsafe {
        core::ptr::write(&raw mut SUBST_STATUS, 0);
        core::ptr::write(&raw mut SUBST_SEEN, false);
    }
}
fn subst_depth() -> u8 {
    unsafe { core::ptr::read(&raw const SUBST_DEPTH) }
}
fn set_subst_depth(d: u8) {
    unsafe { core::ptr::write(&raw mut SUBST_DEPTH, d) };
}
fn source_depth() -> u8 {
    unsafe { core::ptr::read(&raw const SOURCE_DEPTH) }
}
fn set_source_depth(d: u8) {
    unsafe { core::ptr::write(&raw mut SOURCE_DEPTH, d) };
}
fn source_top_func_depth() -> u8 {
    let d = source_depth() as usize;
    if d == 0 {
        0
    } else {
        unsafe { core::ptr::read(&raw const SOURCE_FUNCS)[d - 1] }
    }
}
/// Enter a sourced file (caller checked `source_depth() < SOURCE_MAX`).
#[allow(clippy::deref_addrof)]
fn source_push(func_depth_now: u8) {
    let d = source_depth() as usize;
    unsafe {
        let arr = &mut *(&raw mut SOURCE_FUNCS);
        arr[d] = func_depth_now;
    }
    set_source_depth(d as u8 + 1);
}
fn source_pop() {
    let d = source_depth();
    if d > 0 {
        set_source_depth(d - 1);
    }
}
/// Active loop nesting for `break`/`continue` validation.
static mut LOOP_DEPTH: u64 = 0;
/// Pending loop control (0 none, 1 break, 2 continue) and remaining levels.
static mut CONTROL_KIND: u8 = 0;
static mut CONTROL_LEVELS: u64 = 0;
const CONTROL_BREAK: u8 = 1;
const CONTROL_CONTINUE: u8 = 2;
const CONTROL_RETURN: u8 = 3;
/// Active function recursion depth and positional-parameter frames.
static mut FUNC_DEPTH: u8 = 0;
static mut FUNCS: [Func; MAX_FUNCS] = [NO_FUNC; MAX_FUNCS];
static mut POS_STACK: [PosFrame; MAX_FUNC_DEPTH as usize] = [NO_POS; MAX_FUNC_DEPTH as usize];
#[derive(Clone, Copy)]
struct Func {
    used: bool,
    name_len: u8,
    name: [u8; FUNC_NAME_MAX],
    body_len: u16,
    body: [u8; FUNC_BODY_MAX],
}
const NO_FUNC: Func = Func {
    used: false,
    name_len: 0,
    name: [0; FUNC_NAME_MAX],
    body_len: 0,
    body: [0; FUNC_BODY_MAX],
};
#[derive(Clone, Copy)]
struct PosFrame {
    argc: u8,
    n: u8,
    name_len: u8,
    name: [u8; FUNC_NAME_MAX],
    lens: [u16; POS_MAX],
    vals: [[u8; POS_ARG_MAX]; POS_MAX],
}
const NO_POS: PosFrame = PosFrame {
    argc: 0,
    n: 0,
    name_len: 0,
    name: [0; FUNC_NAME_MAX],
    lens: [0; POS_MAX],
    vals: [[0; POS_ARG_MAX]; POS_MAX],
};
#[allow(clippy::deref_addrof)]
fn funcs() -> &'static mut [Func; MAX_FUNCS] {
    unsafe { &mut *(&raw mut FUNCS) }
}
#[allow(clippy::deref_addrof)]
fn pos_stack() -> &'static mut [PosFrame; MAX_FUNC_DEPTH as usize] {
    unsafe { &mut *(&raw mut POS_STACK) }
}
fn func_depth() -> u8 {
    unsafe { core::ptr::read(&raw const FUNC_DEPTH) }
}
fn set_func_depth(d: u8) {
    unsafe {
        core::ptr::write(&raw mut FUNC_DEPTH, d);
    }
}

#[allow(clippy::deref_addrof)]
fn vars() -> &'static mut [Var; VAR_MAX] {
    unsafe { &mut *(&raw mut VARS) }
}

fn status() -> u64 {
    unsafe { core::ptr::read(&raw const LAST_STATUS) }
}

fn loop_depth() -> u64 {
    unsafe { core::ptr::read(&raw const LOOP_DEPTH) }
}

fn set_loop_depth(d: u64) {
    unsafe {
        core::ptr::write(&raw mut LOOP_DEPTH, d);
    }
}

fn control_kind() -> u8 {
    unsafe { core::ptr::read(&raw const CONTROL_KIND) }
}

fn control_levels() -> u64 {
    unsafe { core::ptr::read(&raw const CONTROL_LEVELS) }
}

fn set_control(kind: u8, levels: u64) {
    unsafe {
        core::ptr::write(&raw mut CONTROL_KIND, kind);
        core::ptr::write(&raw mut CONTROL_LEVELS, levels);
    }
}

fn set_control_levels(levels: u64) {
    unsafe {
        core::ptr::write(&raw mut CONTROL_LEVELS, levels);
    }
}

fn clear_control() {
    set_control(0, 0);
}

fn set_status(s: u64) {
    unsafe {
        core::ptr::write(&raw mut LAST_STATUS, s);
    }
}

/// Look up `name` into `out`; returns the value length (0 also for an
/// undefined variable, which expands to nothing either way).
fn var_value(name: &[u8], out: &mut [u8; VAR_VALUE_MAX]) -> usize {
    let mut i = 0;
    while i < VAR_MAX {
        let v = &vars()[i];
        if v.used && &v.name[..v.name_len as usize] == name {
            let n = v.value_len as usize;
            out[..n].copy_from_slice(&v.value[..n]);
            return n;
        }
        i += 1;
    }
    0
}

fn valid_var_name(name: &[u8]) -> bool {
    if name.is_empty() || !(name[0].is_ascii_alphabetic() || name[0] == b'_') {
        return false;
    }
    name[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn set_var(name: &[u8], value: &[u8]) -> bool {
    if !set_var_local(name, value) {
        return false;
    }
    // An exported variable mirrors every change into the environment table;
    // the child already inherited the old value, so a failed re-export just
    // leaves it stale (reported nowhere, like the historical silent path).
    if let Some(i) = find_var_idx(name) {
        if vars()[i].exported {
            export_env(name, value);
        }
    }
    true
}

/// The storage half of `set_var` (no environment mirroring).
fn set_var_local(name: &[u8], value: &[u8]) -> bool {
    if name.is_empty() || name.len() > VAR_NAME_MAX || value.len() >= VAR_VALUE_MAX {
        return false;
    }
    let mut free = VAR_MAX;
    let mut i = 0;
    while i < VAR_MAX {
        let v = &mut vars()[i];
        if v.used && &v.name[..v.name_len as usize] == name {
            v.value_len = value.len() as u16;
            v.value[..value.len()].copy_from_slice(value);
            return true;
        }
        if !v.used && free == VAR_MAX {
            free = i;
        }
        i += 1;
    }
    if free == VAR_MAX {
        return false;
    }
    let v = &mut vars()[free];
    *v = NO_VAR;
    v.used = true;
    v.name_len = name.len() as u8;
    v.name[..name.len()].copy_from_slice(name);
    v.value_len = value.len() as u16;
    v.value[..value.len()].copy_from_slice(value);
    true
}

/// Index of `name` in the variable table, or `None`.
fn find_var_idx(name: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < VAR_MAX {
        let v = &vars()[i];
        if v.used && &v.name[..v.name_len as usize] == name {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Mirror `name=value` into the process environment (NUL-terminated copies;
/// an empty value deletes). Return value ignored by the callers.
fn export_env(name: &[u8], value: &[u8]) {
    if name.is_empty() || name.len() >= ENV_NAME_MAX || value.len() >= ENV_VALUE_MAX {
        return;
    }
    let mut nbuf = [0u8; ENV_NAME_MAX + 1];
    nbuf[..name.len()].copy_from_slice(name);
    let mut vbuf = [0u8; ENV_VALUE_MAX + 1];
    vbuf[..value.len()].copy_from_slice(value);
    // SAFETY: both buffers are NUL-terminated by the zero fill.
    let n = unsafe { CStr::from_bytes_with_nul_unchecked(&nbuf[..=name.len()]) };
    let v = unsafe { CStr::from_bytes_with_nul_unchecked(&vbuf[..=value.len()]) };
    let _ = env_set(n, v);
}

/// Mark `name` exported (creating it empty when missing) and push the value
/// to the environment. False for a bad name.
fn export_var(name: &[u8]) -> bool {
    if !valid_var_name(name) || name.len() > VAR_NAME_MAX {
        return false;
    }
    let i = match find_var_idx(name) {
        Some(i) => i,
        None => {
            if !set_var_local(name, b"") {
                return false;
            }
            find_var_idx(name).unwrap_or(VAR_MAX)
        }
    };
    if i == VAR_MAX {
        return false;
    }
    let exported_before = vars()[i].exported;
    vars()[i].exported = true;
    if !exported_before {
        let mut value = [0u8; VAR_VALUE_MAX];
        let n = var_value(name, &mut value);
        export_env(name, &value[..n]);
    }
    true
}

/// `unset NAME...`: drop the shell variable (and its environment entry when
/// exported; an empty `env_set` value deletes it). False for a bad name.
fn unset_var(name: &[u8]) -> bool {
    let Some(i) = find_var_idx(name) else {
        return true; // unsetting an unset name is a no-op, like POSIX
    };
    let exported = vars()[i].exported;
    vars()[i] = NO_VAR;
    if exported {
        export_env(name, b"");
    }
    true
}

/// Import the inherited process environment (`SYS_ENV_DUMP`, entry by entry
/// in slot order) as exported shell variables at startup. A value that is
/// too long for a shell variable (256 bytes, one more than the 255-byte
/// limit) is skipped silently: the entry stays in the environment and
/// children still inherit it, but `$NAME` in this shell stays unset.
fn load_env() {
    // 32-byte name + '=' + 255-byte value + NUL, with headroom.
    let mut buf = [0u8; ENV_NAME_MAX + ENV_VALUE_MAX + 1];
    let mut idx = 0u64;
    while idx < ENV_MAX as u64 {
        // SAFETY: `buf` is stack memory the syscall validated writable.
        let n = env_dump(idx, &mut buf);
        if n <= 0 {
            break;
        }
        let line = &buf[..n as usize];
        if let Some(eq) = line.iter().position(|&b| b == b'=') {
            let name = &line[..eq];
            let value = &line[eq + 1..];
            if set_var_local(name, value) {
                if let Some(i) = find_var_idx(name) {
                    vars()[i].exported = true;
                }
            }
        }
        idx += 1;
    }
}

/// Read the fixed root `CONFIG.TXT` at startup. The minimal format is one
/// `NAME=value` per line; blank lines and lines starting with `#` are ignored,
/// values are taken literally (no quotes/expansion), and invalid/oversized
/// lines or a missing file are silently ignored. `CONFIG.TXT` runs AFTER the
/// environment import, so it wins on a name clash and re-exports an imported
/// name (deterministic precedence, documented in the README).
fn load_config() {
    let fd = open_cstr(c"/CONFIG.TXT", O_RDONLY);
    if fd < 0 {
        return;
    }
    let fd = fd as u64;
    let mut buf = [0u8; 1024];
    let mut len = 0usize;
    while len < buf.len() {
        let n = read(fd, &mut buf[len..]);
        if n <= 0 {
            break;
        }
        len += n as usize;
    }
    let _ = close(fd);
    let mut start = 0usize;
    while start < len {
        let end = buf[start..len]
            .iter()
            .position(|&b| b == b'\n')
            .map(|i| start + i)
            .unwrap_or(len);
        let mut line = &buf[start..end];
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        if !line.is_empty() && line[0] != b'#' {
            if let Some((name, value)) = assignment_parts(line) {
                let _ = set_var(name, value);
            }
        }
        start = end + 1;
    }
}

/// Optional boot service supervisor autostart (`/CONFIG.TXT` `SUPERVISOR=1`).
/// Default boot/tests leave it off, so the init shell behaves exactly as
/// before; when enabled, the interactive shell spawns `SUPERVISOR.ELF` in its
/// own background process group and terminates it on shell exit.
static mut AUTO_SUPERVISOR: u64 = 0;

#[allow(clippy::deref_addrof)]
fn auto_supervisor() -> &'static mut u64 {
    // SAFETY: single-threaded shell state.
    unsafe { &mut *(&raw mut AUTO_SUPERVISOR) }
}

fn maybe_start_supervisor(interactive: bool) {
    if !interactive {
        return;
    }
    let mut value = [0u8; VAR_VALUE_MAX];
    let n = var_value(b"SUPERVISOR", &mut value);
    if n != 1 || value[0] != b'1' {
        return;
    }
    let pid = spawn_flags(c"/SUPERVISOR.ELF", &[c"/SUPERVISOR.ELF"], SPAWN_PGID_NEW);
    if pid > 0 {
        *auto_supervisor() = pid as u64;
    } else {
        err_puts("sh: supervisor: cannot start\n");
    }
}

fn stop_auto_supervisor() {
    let pid = *auto_supervisor();
    if pid == 0 {
        return;
    }
    *auto_supervisor() = 0;
    let _ = kill(pid, SIGTERM);
    let mut tries = 0;
    loop {
        let r = wait_flags(pid, None, WNOHANG);
        if r == pid as i64 || r < 0 {
            break;
        }
        if tries >= 20 {
            let _ = kill(pid, SIGKILL);
            let _ = wait_flags(pid, None, 0);
            break;
        }
        let _ = sleep_ms(100);
        tries += 1;
    }
}

/// A valid `NAME=value` token: the name is an ASCII identifier and the first
/// `=` follows it. The value may be empty. This is used both for assignment
/// detection and to suppress glob expansion on the right-hand side.
fn assignment_parts(word: &[u8]) -> Option<(&[u8], &[u8])> {
    if word.is_empty() || !(word[0].is_ascii_alphabetic() || word[0] == b'_') {
        return None;
    }
    let mut i = 1;
    while i < word.len() && (word[i].is_ascii_alphanumeric() || word[i] == b'_') {
        i += 1;
    }
    if i >= word.len() || word[i] != b'=' {
        return None;
    }
    Some((&word[..i], &word[i + 1..]))
}

/// Apply assignment tokens at the start of `tokens` (already expanded), then
/// remove them from the token arrays. Returns `Some(true)` when the command
/// consisted only of assignments, `Some(false)` when a command remains, or
/// `None` on a variable-table/name error.
fn apply_assignments(
    buf: &[u8; TOK_BUF],
    starts: &mut [usize; MAX_TOK],
    ends: &mut [usize; MAX_TOK],
    ntok: &mut usize,
) -> Option<bool> {
    let mut first = 0;
    while first < *ntok {
        let w = &buf[starts[first]..ends[first]];
        let Some((name, value)) = assignment_parts(w) else {
            break;
        };
        if !set_var(name, value) {
            return None;
        }
        first += 1;
    }
    if first == 0 {
        return Some(false);
    }
    if first == *ntok {
        return Some(true);
    }
    let mut i = first;
    while i < *ntok {
        starts[i - first] = starts[i];
        ends[i - first] = ends[i];
        i += 1;
    }
    *ntok -= first;
    Some(false)
}

#[derive(Clone, Copy)]
struct HistLine {
    len: u16,
    buf: [u8; LINE_BUF],
}

const NO_HIST: HistLine = HistLine {
    len: 0,
    buf: [0; LINE_BUF],
};

static mut HIST: [HistLine; HIST_MAX] = [NO_HIST; HIST_MAX];
static mut HIST_TOTAL: u64 = 0;

#[allow(clippy::deref_addrof)]
fn hist() -> &'static mut [HistLine; HIST_MAX] {
    unsafe { &mut *(&raw mut HIST) }
}

fn hist_total() -> u64 {
    unsafe { core::ptr::read(&raw const HIST_TOTAL) }
}

fn hist_add(line: &[u8]) {
    if line.is_empty() || line.len() >= LINE_BUF {
        return;
    }
    let total = hist_total();
    let slot = (total as usize) % HIST_MAX;
    let h = &mut hist()[slot];
    h.len = line.len() as u16;
    h.buf[..line.len()].copy_from_slice(line);
    unsafe {
        core::ptr::write(&raw mut HIST_TOTAL, total + 1);
    }
}

/// Absolute history number `n` (1-based) into `out`. Entries older than the
/// 32-line ring are gone.
fn hist_get(n: u64, out: &mut [u8; LINE_BUF]) -> Option<usize> {
    let total = hist_total();
    if n == 0 || n > total || n + HIST_MAX as u64 <= total {
        return None;
    }
    let slot = ((n - 1) as usize) % HIST_MAX;
    let h = &hist()[slot];
    let len = h.len as usize;
    out[..len].copy_from_slice(&h.buf[..len]);
    Some(len)
}

fn is_blank(s: &[u8]) -> bool {
    let mut i = 0;
    while i < s.len() {
        if s[i] != b' ' && s[i] != b'\t' {
            return false;
        }
        i += 1;
    }
    true
}

fn trim(s: &[u8]) -> &[u8] {
    let mut a = 0;
    while a < s.len() && (s[a] == b' ' || s[a] == b'\t') {
        a += 1;
    }
    let mut b = s.len();
    while b > a && (s[b - 1] == b' ' || s[b - 1] == b'\t') {
        b -= 1;
    }
    &s[a..b]
}

/// Expand `!!`/`!N` outside quotes and after a non-escaped `!`. `!` in a
/// single or double quoted span and `\!` stay literal. The executed line is
/// written to `out`; history itself is never re-expanded.
fn history_expand(input: &[u8], out: &mut [u8; HIST_BUF]) -> Result<usize, &'static str> {
    let mut o = 0usize;
    let mut i = 0usize;
    let mut single = false;
    let mut double = false;
    while i < input.len() {
        let b = input[i];
        if single {
            if o == HIST_BUF {
                return Err("line too long\n");
            }
            out[o] = b;
            o += 1;
            if b == b'\'' {
                single = false;
            }
            i += 1;
            continue;
        }
        if b == b'\'' && !double {
            if o == HIST_BUF {
                return Err("line too long\n");
            }
            out[o] = b;
            o += 1;
            single = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            if o == HIST_BUF {
                return Err("line too long\n");
            }
            out[o] = b;
            o += 1;
            double = !double;
            i += 1;
            continue;
        }
        if b == b'\\' {
            if o + 2 > HIST_BUF {
                return Err("line too long\n");
            }
            out[o] = b;
            o += 1;
            i += 1;
            if i < input.len() {
                out[o] = input[i];
                o += 1;
                i += 1;
            }
            continue;
        }
        // Arithmetic expansion may contain `!`/`!=`/`!!`; copy it verbatim
        // so history expansion never rewrites part of an arithmetic expression.
        if b == b'$' && i + 2 < input.len() && input[i + 1] == b'(' && input[i + 2] == b'(' {
            let end = arith_end(input, i)?;
            let n = end - i;
            if o + n > HIST_BUF {
                return Err("line too long\n");
            }
            out[o..o + n].copy_from_slice(&input[i..end]);
            o += n;
            i = end;
            continue;
        }
        if !double && b == b'!' {
            // `!` followed by a blank (or end of line) is the pipeline
            // negation word, not history (`! cmd`).
            let next_blank = i + 1 >= input.len() || matches!(input[i + 1], b' ' | b'\t');
            let mut n = 0u64;
            let mut j = i + 1;
            let mut have = false;
            if j < input.len() && input[j] == b'!' {
                n = hist_total();
                j += 1;
                have = true;
            } else if j < input.len() && input[j] == b'-' {
                // `!-N`: the Nth previous event.
                j += 1;
                let mut back = 0u64;
                while j < input.len() && input[j].is_ascii_digit() {
                    back = back
                        .saturating_mul(10)
                        .saturating_add((input[j] - b'0') as u64);
                    j += 1;
                    have = true;
                }
                if have {
                    let total = hist_total();
                    n = if back >= 1 && back <= total {
                        total + 1 - back
                    } else {
                        0
                    };
                }
            } else {
                while j < input.len() && input[j].is_ascii_digit() {
                    n = n
                        .saturating_mul(10)
                        .saturating_add((input[j] - b'0') as u64);
                    j += 1;
                    have = true;
                }
                if !have && !next_blank {
                    // `!str`: the newest history line starting with `str`.
                    // The prefix must start with a word character (a letter,
                    // digit, `_`, `/`, `.` or `-`); anything else (`!=`,
                    // `!$`, ...) keeps the `!` literal so operators and the
                    // negation word never trigger a search.
                    let word_start = input[j].is_ascii_alphanumeric()
                        || matches!(input[j], b'_' | b'/' | b'.' | b'-' | b'[' | b'{' | b'"');
                    let mut k = j;
                    while k < input.len()
                        && !matches!(input[k], b' ' | b'\t' | b'\n' | b';' | b'|' | b'&')
                    {
                        k += 1;
                    }
                    let prefix = &input[j..k];
                    if word_start && !prefix.is_empty() && prefix.len() <= 64 {
                        let total = hist_total();
                        let mut cand = total;
                        let mut found = 0usize;
                        let mut line = [0u8; LINE_BUF];
                        // Newest first; entries older than the ring are gone.
                        let first = total.saturating_sub(HIST_MAX as u64) + 1;
                        while cand >= first {
                            if let Some(len) = hist_get(cand, &mut line) {
                                if line[..len].starts_with(prefix) {
                                    found = len;
                                    break;
                                }
                            }
                            if cand == 0 {
                                break;
                            }
                            cand -= 1;
                        }
                        if found > 0 {
                            if o + found > HIST_BUF {
                                return Err("line too long\n");
                            }
                            out[o..o + found].copy_from_slice(&line[..found]);
                            o += found;
                            i = k;
                            continue;
                        }
                        return Err("event not found\n");
                    }
                }
            }
            if have {
                let mut line = [0u8; LINE_BUF];
                let Some(len) = hist_get(n, &mut line) else {
                    return Err("event not found\n");
                };
                if o + len > HIST_BUF {
                    return Err("line too long\n");
                }
                out[o..o + len].copy_from_slice(&line[..len]);
                o += len;
                i = j;
                continue;
            }
        }
        if o == HIST_BUF {
            return Err("line too long\n");
        }
        out[o] = b;
        o += 1;
        i += 1;
    }
    Ok(o)
}

/// The prompt: `$PS1` (expanded for `$NAME`/`${NAME}`/`$?` only -- no
/// substitution, arithmetic or command substitution) when the variable is
/// non-empty, else the historical exact `$ ` (the tests' prompt contract).
/// Fixed buffers only; an over-long expansion truncates.
fn print_prompt() {
    let mut ps1 = [0u8; VAR_VALUE_MAX];
    let n = var_value(b"PS1", &mut ps1);
    if n == 0 {
        puts("$ ");
        return;
    }
    let fmt = &ps1[..n];
    let mut out = [0u8; VAR_VALUE_MAX * 2];
    let mut olen = 0usize;
    let mut i = 0usize;
    // Append a slice to `out`.
    let mut emit = |chunk: &[u8]| {
        if olen + chunk.len() <= out.len() {
            out[olen..olen + chunk.len()].copy_from_slice(chunk);
            olen += chunk.len();
            true
        } else {
            false
        }
    };
    while i < fmt.len() {
        let b = fmt[i];
        if b == b'$' && i + 1 < fmt.len() {
            // Only `$?`, `$NAME` and `${NAME}`: a `$` before anything else
            // stays literal (the prompt is never a command).
            let mut value = [0u8; VAR_VALUE_MAX];
            let mut vlen = 0usize;
            let mut used = 1usize;
            if fmt[i + 1] == b'?' {
                let mut d = [0u8; 20];
                let mut v = status();
                let mut k = d.len();
                loop {
                    k -= 1;
                    d[k] = b'0' + (v % 10) as u8;
                    v /= 10;
                    if v == 0 {
                        break;
                    }
                }
                vlen = d.len() - k;
                value[..vlen].copy_from_slice(&d[k..]);
                used = 2;
            } else if fmt[i + 1] == b'{' {
                let mut j = i + 2;
                let mut name = [0u8; VAR_NAME_MAX];
                let mut nlen = 0usize;
                while j < fmt.len() && fmt[j] != b'}' && nlen < VAR_NAME_MAX {
                    name[nlen] = fmt[j];
                    nlen += 1;
                    j += 1;
                }
                if j < fmt.len() && fmt[j] == b'}' && valid_var_name(&name[..nlen]) {
                    vlen = var_value(&name[..nlen], &mut value);
                    used = j + 1 - i;
                }
            } else if fmt[i + 1].is_ascii_alphabetic() || fmt[i + 1] == b'_' {
                let mut j = i + 1;
                let mut name = [0u8; VAR_NAME_MAX];
                let mut nlen = 0usize;
                while j < fmt.len()
                    && (fmt[j].is_ascii_alphanumeric() || fmt[j] == b'_')
                    && nlen < VAR_NAME_MAX
                {
                    name[nlen] = fmt[j];
                    nlen += 1;
                    j += 1;
                }
                vlen = var_value(&name[..nlen], &mut value);
                used = j - i;
            }
            if vlen == 0 && used == 1 {
                // A literal `$` (no expansion matched).
                if !emit(b"$") {
                    break;
                }
            } else if !emit(&value[..vlen]) {
                break;
            }
            i += used;
            continue;
        }
        if !emit(&[b]) {
            break;
        }
        i += 1;
    }
    write_all(STDOUT_FILENO, &out[..olen]);
}

fn history_only(line: &[u8]) -> bool {
    trim(line) == b"history"
}

#[derive(Clone, Copy, PartialEq)]
enum Sep {
    End,
    Semi,
    And,
    Or,
}

#[derive(Clone, Copy)]
struct ListItem {
    start: usize,
    end: usize,
    background: bool,
    next: Sep,
}

/// Split a raw line at unquoted `;`, `&&`, `||` and `&`. The command spans
/// keep their quotes/escapes for the per-command tokenizer. `&` marks the
/// preceding command background and otherwise behaves like `;`; it may only
/// be followed by another command or end of line (`a & && b` is an error).
fn split_list(line: &[u8], out: &mut [ListItem; MAX_LIST]) -> Result<usize, &'static str> {
    let mut n = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    let mut single = false;
    let mut double = false;
    while i < line.len() {
        let b = line[i];
        if single {
            if b == b'\'' {
                single = false;
            }
            i += 1;
            continue;
        }
        if double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'$' && i + 1 < line.len() && line[i + 1] == b'(' {
                if i + 2 < line.len() && line[i + 2] == b'(' {
                    i = arith_end(line, i)?;
                } else {
                    i = subst_end(line, i)?;
                }
                continue;
            }
            if b == b'"' {
                double = false;
            }
            i += 1;
            continue;
        }
        if b == b'\'' {
            single = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            double = true;
            i += 1;
            continue;
        }
        if b == b'\\' {
            i += 2;
            continue;
        }
        if b == b'$' && i + 1 < line.len() && line[i + 1] == b'(' {
            if i + 2 < line.len() && line[i + 2] == b'(' {
                i = arith_end(line, i)?;
            } else {
                i = subst_end(line, i)?;
            }
            continue;
        }
        if b == b'&' && i > 0 && line[i - 1] == b'>' {
            i += 1;
            continue;
        }
        let mut sep_len = 1usize;
        let next: Sep;
        let background: bool;
        if b == b';' {
            next = Sep::Semi;
            background = false;
        } else if b == b'&' && i + 1 < line.len() && line[i + 1] == b'&' {
            sep_len = 2;
            next = Sep::And;
            background = false;
        } else if b == b'|' && i + 1 < line.len() && line[i + 1] == b'|' {
            sep_len = 2;
            next = Sep::Or;
            background = false;
        } else if b == b'&' {
            background = true;
            next = Sep::Semi;
        } else {
            i += 1;
            continue;
        }
        let end = i;
        if is_blank(&line[start..end]) {
            return Err("syntax error\n");
        }
        if n == MAX_LIST {
            return Err("too many list commands\n");
        }
        // Find the next non-space byte for the trailing/separator checks.
        let mut j = i + sep_len;
        while j < line.len() && (line[j] == b' ' || line[j] == b'\t') {
            j += 1;
        }
        if background {
            if j == line.len() {
                out[n] = ListItem {
                    start,
                    end,
                    background: true,
                    next: Sep::End,
                };
                n += 1;
                start = j;
                break;
            }
            // `&` cannot be followed by another list operator.
            let bad = line[j] == b';'
                || line[j] == b'&'
                || (line[j] == b'|' && j + 1 < line.len() && line[j + 1] == b'|');
            if bad {
                return Err("syntax error\n");
            }
            out[n] = ListItem {
                start,
                end,
                background: true,
                next: Sep::Semi,
            };
            n += 1;
            start = j;
            i = j;
            continue;
        }
        if next == Sep::Semi {
            if j == line.len() {
                out[n] = ListItem {
                    start,
                    end,
                    background: false,
                    next: Sep::End,
                };
                n += 1;
                start = j;
                break;
            }
            out[n] = ListItem {
                start,
                end,
                background: false,
                next: Sep::Semi,
            };
            n += 1;
            start = j;
            i = j;
            continue;
        }
        // && and || need a following command.
        if j == line.len() {
            return Err("syntax error\n");
        }
        out[n] = ListItem {
            start,
            end,
            background: false,
            next,
        };
        n += 1;
        start = j;
        i = j;
    }
    if start < line.len() {
        if !is_blank(&line[start..]) {
            if n == MAX_LIST {
                return Err("too many list commands\n");
            }
            out[n] = ListItem {
                start,
                end: line.len(),
                background: false,
                next: Sep::End,
            };
            n += 1;
        }
    } else if n == 0 || (n > 0 && out[n - 1].next != Sep::End) {
        // Only reachable for an empty line or an unterminated `&&`/`||`.
        if n > 0 {
            return Err("syntax error\n");
        }
    }
    Ok(n)
}

fn tok_push(
    tok_buf: &mut [u8; TOK_BUF],
    tok_len: &mut usize,
    starts: &mut [usize; MAX_TOK],
    ends: &mut [usize; MAX_TOK],
    n: &mut usize,
    bytes: &[u8],
) -> Result<(), &'static str> {
    if *n == MAX_TOK {
        return Err("too many words\n");
    }
    if *tok_len + bytes.len() + 1 > TOK_BUF {
        return Err("command too long\n");
    }
    let start = *tok_len;
    tok_buf[start..start + bytes.len()].copy_from_slice(bytes);
    *tok_len += bytes.len();
    tok_buf[*tok_len] = 0;
    starts[*n] = start;
    ends[*n] = *tok_len;
    *tok_len += 1;
    *n += 1;
    Ok(())
}

fn word_push(
    word: &mut [u8; WORD_BUF],
    mask: &mut [bool; WORD_BUF],
    len: &mut usize,
    b: u8,
    quoted: bool,
) -> Result<(), &'static str> {
    if *len == WORD_BUF {
        return Err("word too long\n");
    }
    word[*len] = b;
    mask[*len] = quoted;
    *len += 1;
    Ok(())
}

fn has_glob(word: &[u8], mask: &[bool]) -> bool {
    let mut i = 0;
    while i < word.len() {
        let b = word[i];
        if !mask[i] {
            if b == b'*' || b == b'?' {
                return true;
            }
            if b == b'[' {
                // A bracket class only counts when a closing unquoted `]`
                // follows (a lone `[` stays a literal).
                let mut j = i + 1;
                // A `]` first in the class is a literal member.
                if j < word.len() && word[j] == b']' && !mask[j] {
                    j += 1;
                }
                while j < word.len() && (word[j] != b']' || mask[j]) {
                    j += 1;
                }
                if j < word.len() {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn glob_match(pat: &[u8], pmask: &[bool], name: &[u8], fold: bool) -> bool {
    if pat.is_empty() {
        return name.is_empty();
    }
    let c = pat[0];
    if c == b'*' && !pmask[0] {
        if glob_match(&pat[1..], &pmask[1..], name, fold) {
            return true;
        }
        if name.is_empty() {
            return false;
        }
        let step = utf8_unit_len(name);
        return glob_match(pat, pmask, &name[step..], fold);
    }
    if name.is_empty() {
        return false;
    }
    if c == b'?' && !pmask[0] {
        let step = utf8_unit_len(name);
        return glob_match(&pat[1..], &pmask[1..], &name[step..], fold);
    }
    if c == b'[' && !pmask[0] {
        // Bracket class: reuse the case-expression matcher (codepoint-exact
        // even on case-insensitive mounts, matching `case`).
        let ulen = utf8_unit_len(name);
        if let Some((m, next)) = class_match(pat, pmask, 0, &name[..ulen]) {
            if m {
                return glob_match(&pat[next..], &pmask[next..], &name[ulen..], fold);
            }
            return false;
        }
        // No closing `]`: the `[` is a literal (fall through).
    }
    let eq = if fold {
        c.eq_ignore_ascii_case(&name[0])
    } else {
        c == name[0]
    };
    eq && glob_match(&pat[1..], &pmask[1..], &name[1..], fold)
}

fn build_prefix(
    base: &[u8],
    absolute: bool,
    comp: &[u8],
    out: &mut [u8; PATH_BUF],
) -> Option<usize> {
    let mut n = 0usize;
    if base.is_empty() {
        if absolute {
            out[0] = b'/';
            n = 1;
        }
    } else {
        if base.len() > PATH_BUF {
            return None;
        }
        out[..base.len()].copy_from_slice(base);
        n = base.len();
        if !(n == 1 && out[0] == b'/') {
            if n == PATH_BUF {
                return None;
            }
            out[n] = b'/';
            n += 1;
        }
    }
    if n + comp.len() > PATH_BUF {
        return None;
    }
    out[n..n + comp.len()].copy_from_slice(comp);
    Some(n + comp.len())
}

/// Recursive path-component glob. `prefix` is the already-matched path;
/// `pos` points at the raw word. Literal components are kept, wildcard
/// components list the directory and recurse; the final match is appended as
/// a token. Returns whether at least one match was appended.
#[allow(clippy::too_many_arguments)]
fn glob_walk(
    word: &[u8],
    mask: &[bool; WORD_BUF],
    mut pos: usize,
    prefix: &[u8],
    absolute: bool,
    depth: usize,
    tok_buf: &mut [u8; TOK_BUF],
    tok_len: &mut usize,
    starts: &mut [usize; MAX_TOK],
    ends: &mut [usize; MAX_TOK],
    n: &mut usize,
) -> Result<bool, &'static str> {
    if depth > 16 {
        return Err("path too long\n");
    }
    while pos < word.len() && word[pos] == b'/' {
        pos += 1;
    }
    if pos >= word.len() {
        if prefix.is_empty() {
            return Ok(false);
        }
        tok_push(tok_buf, tok_len, starts, ends, n, prefix)?;
        return Ok(true);
    }
    let start = pos;
    while pos < word.len() && word[pos] != b'/' {
        pos += 1;
    }
    let comp = &word[start..pos];
    let cmask = &mask[start..pos];
    let more = pos < word.len();
    let wild = has_glob(comp, cmask);
    if !wild {
        let mut child = [0u8; PATH_BUF];
        let Some(clen) = build_prefix(prefix, absolute, comp, &mut child) else {
            return Err("path too long\n");
        };
        if more {
            return glob_walk(
                word,
                mask,
                pos,
                &child[..clen],
                absolute,
                depth + 1,
                tok_buf,
                tok_len,
                starts,
                ends,
                n,
            );
        }
        // A final literal after an earlier wildcard must exist.
        let mut cbuf = [0u8; PATH_BUF + 1];
        cbuf[..clen].copy_from_slice(&child[..clen]);
        cbuf[clen] = 0;
        let cstr = unsafe { CStr::from_bytes_with_nul_unchecked(&cbuf[..=clen]) };
        let mut st = Stat { size: 0, kind: 0 };
        if stat(cstr, &mut st) == 0 {
            tok_push(tok_buf, tok_len, starts, ends, n, &child[..clen])?;
            return Ok(true);
        }
        return Ok(false);
    }

    let mut dirbuf = [0u8; PATH_BUF + 1];
    let dir: &[u8] = if prefix.is_empty() {
        if absolute {
            b"/"
        } else {
            b"."
        }
    } else {
        prefix
    };
    if dir.len() > PATH_BUF {
        return Err("path too long\n");
    }
    dirbuf[..dir.len()].copy_from_slice(dir);
    dirbuf[dir.len()] = 0;
    let cstr = unsafe { CStr::from_bytes_with_nul_unchecked(&dirbuf[..=dir.len()]) };
    let fold = !Path::resolve(dir)
        .map(|p| p.is_case_sensitive())
        .unwrap_or(true);
    let fd = open_cstr(cstr, O_RDONLY);
    if fd < 0 {
        return Ok(false);
    }
    let fd = fd as u64;
    let mut ents = [DirEnt::EMPTY; 4];
    let mut any = false;
    loop {
        let got = getdents(fd, &mut ents);
        if got <= 0 {
            break;
        }
        let mut k = 0;
        while k < got as usize {
            let e = &ents[k];
            let name = &e.name[..e.name_len as usize];
            if glob_match(comp, cmask, name, fold) {
                let mut child = [0u8; PATH_BUF];
                let Some(clen) = build_prefix(prefix, absolute, name, &mut child) else {
                    close(fd);
                    return Err("path too long\n");
                };
                if more {
                    if e.kind == KIND_DIR
                        && glob_walk(
                            word,
                            mask,
                            pos,
                            &child[..clen],
                            absolute,
                            depth + 1,
                            tok_buf,
                            tok_len,
                            starts,
                            ends,
                            n,
                        )?
                    {
                        any = true;
                    }
                } else {
                    tok_push(tok_buf, tok_len, starts, ends, n, &child[..clen])?;
                    any = true;
                }
            }
            k += 1;
        }
    }
    close(fd);
    Ok(any)
}

/// Expand wildcard path components. The literal parts are kept; every
/// wildcard component lists the corresponding directory. A quoted wildcard
/// character is literal. The case rule comes from [`Path`] (FAT ASCII
/// case-insensitive, `/tmp`, `/proc`, `/dev` exact).
#[allow(clippy::too_many_arguments)]
fn glob_emit(
    word: &[u8],
    mask: &[bool; WORD_BUF],
    tok_buf: &mut [u8; TOK_BUF],
    tok_len: &mut usize,
    starts: &mut [usize; MAX_TOK],
    ends: &mut [usize; MAX_TOK],
    n: &mut usize,
) -> Result<bool, &'static str> {
    if !has_glob(word, &mask[..word.len()]) {
        return Ok(false);
    }
    let prefix = [0u8; PATH_BUF];
    let absolute = word.first() == Some(&b'/');
    glob_walk(
        word,
        mask,
        0,
        &prefix[..0],
        absolute,
        0,
        tok_buf,
        tok_len,
        starts,
        ends,
        n,
    )
}

#[allow(clippy::too_many_arguments)]
fn emit_word(
    word: &[u8; WORD_BUF],
    mask: &[bool; WORD_BUF],
    wlen: usize,
    started: &mut bool,
    tok_buf: &mut [u8; TOK_BUF],
    tok_len: &mut usize,
    starts: &mut [usize; MAX_TOK],
    ends: &mut [usize; MAX_TOK],
    n: &mut usize,
) -> Result<(), &'static str> {
    if !*started {
        return Ok(());
    }
    let w = &word[..wlen];
    let is_assign = assignment_parts(w).is_some();
    if !is_assign && has_glob(w, mask) {
        if !glob_emit(w, mask, tok_buf, tok_len, starts, ends, n)? {
            tok_push(tok_buf, tok_len, starts, ends, n, w)?;
        }
    } else {
        tok_push(tok_buf, tok_len, starts, ends, n, w)?;
    }
    *started = false;
    Ok(())
}

/// True when `cmd[i..]` starts an UNQUOTED-context `$@`/`${@}` (the field-
/// splitting form; `$*` always joins). `i` points at the `$`.
fn is_split_at(cmd: &[u8], i: usize) -> bool {
    if i + 1 >= cmd.len() || cmd[i] != b'$' {
        return false;
    }
    match cmd[i + 1] {
        b'@' => true,
        b'{' => i + 2 < cmd.len() && cmd[i + 2] == b'@' && i + 3 < cmd.len() && cmd[i + 3] == b'}',
        _ => false,
    }
}

/// Emit the current word (if any) and push every positional parameter of the
/// current frame as its own token (the field-splitting `$@`). Returns false
/// when the frame is empty (the caller then treats it as an empty expansion:
/// an empty `"$@"` contributes no token at all).
// Clippy: the parameter shape mirrors `emit_word`/`tok_push` (the shell's
// allocation-free token pipeline); restructuring it would duplicate buffers.
#[allow(clippy::too_many_arguments)]
fn emit_split_at(
    word: &mut [u8; WORD_BUF],
    mask: &mut [bool; WORD_BUF],
    wlen: &mut usize,
    started: &mut bool,
    tok_buf: &mut [u8; TOK_BUF],
    tok_len: &mut usize,
    starts: &mut [usize; MAX_TOK],
    ends: &mut [usize; MAX_TOK],
    n: &mut usize,
) -> Result<bool, &'static str> {
    let f = *cur_pos();
    if f.n == 0 {
        // Empty frame: drop the partial word entirely (an empty `"$@"` is no
        // field) and let the caller reset its started state.
        *wlen = 0;
        return Ok(false);
    }
    emit_word(
        word, mask, *wlen, started, tok_buf, tok_len, starts, ends, n,
    )?;
    *wlen = 0;
    let mut k = 0usize;
    while k < f.n as usize {
        let len = f.lens[k] as usize;
        tok_push(tok_buf, tok_len, starts, ends, n, &f.vals[k][..len])?;
        k += 1;
    }
    Ok(true)
}

fn tokenize(
    cmd: &[u8],
    tok_buf: &mut [u8; TOK_BUF],
    starts: &mut [usize; MAX_TOK],
    ends: &mut [usize; MAX_TOK],
) -> Result<usize, &'static str> {
    let mut word = [0u8; WORD_BUF];
    let mut mask = [false; WORD_BUF];
    let mut wlen = 0usize;
    let mut started = false;
    let mut tok_len = 0usize;
    let mut n = 0usize;
    let mut i = 0usize;
    while i < cmd.len() {
        let b = cmd[i];
        match b {
            b' ' | b'\t' => {
                emit_word(
                    &word,
                    &mask,
                    wlen,
                    &mut started,
                    tok_buf,
                    &mut tok_len,
                    starts,
                    ends,
                    &mut n,
                )?;
                wlen = 0;
                i += 1;
            }
            b'\'' => {
                started = true;
                i += 1;
                while i < cmd.len() && cmd[i] != b'\'' {
                    word_push(&mut word, &mut mask, &mut wlen, cmd[i], true)?;
                    i += 1;
                }
                if i == cmd.len() {
                    return Err("syntax error\n");
                }
                i += 1;
            }
            b'"' => {
                started = true;
                i += 1;
                while i < cmd.len() && cmd[i] != b'"' {
                    if cmd[i] == b'\\' && i + 1 < cmd.len() {
                        let nx = cmd[i + 1];
                        if nx == b'$' || nx == b'"' || nx == b'\\' {
                            word_push(&mut word, &mut mask, &mut wlen, nx, true)?;
                            i += 2;
                        } else {
                            word_push(&mut word, &mut mask, &mut wlen, b'\\', true)?;
                            i += 1;
                        }
                    } else if cmd[i] == b'$' {
                        // `"$@"` splits into one token per parameter; the
                        // surrounding quote characters only quote each
                        // parameter individually (an empty frame contributes
                        // no token at all).
                        if is_split_at(cmd, i) {
                            if !emit_split_at(
                                &mut word,
                                &mut mask,
                                &mut wlen,
                                &mut started,
                                tok_buf,
                                &mut tok_len,
                                starts,
                                ends,
                                &mut n,
                            )? {
                                // An empty frame dropped the partial word;
                                // nothing else in this quoted span may turn
                                // it back into an empty token (e.g. `""`
                                // after it stays its own empty token).
                                started = false;
                            }
                            i += if cmd[i + 1] == b'{' { 4 } else { 2 };
                        } else {
                            i = expand_dollar(
                                cmd,
                                i,
                                &mut word,
                                &mut mask,
                                &mut wlen,
                                true,
                                &mut started,
                            )?;
                        }
                    } else {
                        word_push(&mut word, &mut mask, &mut wlen, cmd[i], true)?;
                        i += 1;
                    }
                }
                if i == cmd.len() {
                    return Err("syntax error\n");
                }
                i += 1;
            }
            b'\\' => {
                if i + 1 >= cmd.len() {
                    return Err("syntax error\n");
                }
                word_push(&mut word, &mut mask, &mut wlen, cmd[i + 1], true)?;
                started = true;
                i += 2;
            }
            b'$' => {
                // Unquoted `$@` splits into one token per parameter (the
                // design's simplified splitting: `a"$@"b` yields `a`, the
                // parameters, `b`).
                if is_split_at(cmd, i) {
                    if !emit_split_at(
                        &mut word,
                        &mut mask,
                        &mut wlen,
                        &mut started,
                        tok_buf,
                        &mut tok_len,
                        starts,
                        ends,
                        &mut n,
                    )? {
                        started = false;
                    }
                    i += if cmd[i + 1] == b'{' { 4 } else { 2 };
                } else {
                    i = expand_dollar(
                        cmd,
                        i,
                        &mut word,
                        &mut mask,
                        &mut wlen,
                        false,
                        &mut started,
                    )?;
                }
            }
            b'|' => {
                emit_word(
                    &word,
                    &mask,
                    wlen,
                    &mut started,
                    tok_buf,
                    &mut tok_len,
                    starts,
                    ends,
                    &mut n,
                )?;
                wlen = 0;
                tok_push(tok_buf, &mut tok_len, starts, ends, &mut n, b"|")?;
                i += 1;
            }
            b'<' => {
                if i + 1 < cmd.len() && cmd[i + 1] == b'<' {
                    // Here-document operator. The BODY lives in the compound
                    // source (the raw lexer skipped it); the simple-command
                    // span the executor passes here ends at the tag word, so
                    // the executor resolves the body from the FULL source
                    // through the HdocRef the compound path collected.
                    emit_word(
                        &word,
                        &mask,
                        wlen,
                        &mut started,
                        tok_buf,
                        &mut tok_len,
                        starts,
                        ends,
                        &mut n,
                    )?;
                    wlen = 0;
                    tok_push(tok_buf, &mut tok_len, starts, ends, &mut n, b"<<")?;
                    i += 2;
                } else {
                    emit_word(
                        &word,
                        &mask,
                        wlen,
                        &mut started,
                        tok_buf,
                        &mut tok_len,
                        starts,
                        ends,
                        &mut n,
                    )?;
                    wlen = 0;
                    tok_push(tok_buf, &mut tok_len, starts, ends, &mut n, b"<")?;
                    i += 1;
                }
            }
            b'2' if !started && i + 1 < cmd.len() && cmd[i + 1] == b'>' => {
                wlen = 0;
                if i + 2 < cmd.len() && cmd[i + 2] == b'&' {
                    tok_push(tok_buf, &mut tok_len, starts, ends, &mut n, b"2>&")?;
                    i += 3;
                } else if i + 2 < cmd.len() && cmd[i + 2] == b'>' {
                    tok_push(tok_buf, &mut tok_len, starts, ends, &mut n, b"2>>")?;
                    i += 3;
                } else {
                    tok_push(tok_buf, &mut tok_len, starts, ends, &mut n, b"2>")?;
                    i += 2;
                }
            }
            b'1' if !started && i + 2 < cmd.len() && cmd[i + 1] == b'>' && cmd[i + 2] == b'&' => {
                wlen = 0;
                tok_push(tok_buf, &mut tok_len, starts, ends, &mut n, b"1>&")?;
                i += 3;
            }
            b'>' => {
                emit_word(
                    &word,
                    &mask,
                    wlen,
                    &mut started,
                    tok_buf,
                    &mut tok_len,
                    starts,
                    ends,
                    &mut n,
                )?;
                wlen = 0;
                if i + 1 < cmd.len() && cmd[i + 1] == b'>' {
                    tok_push(tok_buf, &mut tok_len, starts, ends, &mut n, b">>")?;
                    i += 2;
                } else if i + 1 < cmd.len() && cmd[i + 1] == b'&' {
                    tok_push(tok_buf, &mut tok_len, starts, ends, &mut n, b">&")?;
                    i += 2;
                } else {
                    tok_push(tok_buf, &mut tok_len, starts, ends, &mut n, b">")?;
                    i += 1;
                }
            }
            b'&' | b';' => return Err("syntax error\n"),
            _ => {
                word_push(&mut word, &mut mask, &mut wlen, b, false)?;
                started = true;
                i += 1;
            }
        }
    }
    emit_word(
        &word,
        &mask,
        wlen,
        &mut started,
        tok_buf,
        &mut tok_len,
        starts,
        ends,
        &mut n,
    )?;
    Ok(n)
}

/// Strict signed decimal i64 parser (optional +/-; rejects whitespace, empty,
/// and out-of-range values).
fn parse_i64_strict(s: &[u8]) -> Option<i64> {
    if s.is_empty() {
        return None;
    }
    let mut i = 0usize;
    let mut neg = false;
    if s[0] == b'+' || s[0] == b'-' {
        neg = s[0] == b'-';
        i = 1;
        if i == s.len() {
            return None;
        }
    }
    let mut mag: u64 = 0;
    while i < s.len() {
        let d = s[i].wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        mag = mag.checked_mul(10)?.checked_add(d as u64)?;
        i += 1;
    }
    if neg {
        if mag == (i64::MAX as u64) + 1 {
            Some(i64::MIN)
        } else if mag <= i64::MAX as u64 {
            Some(-(mag as i64))
        } else {
            None
        }
    } else if mag <= i64::MAX as u64 {
        Some(mag as i64)
    } else {
        None
    }
}

/// Append the decimal text of `v` to the word (signed; `i64::MIN` handled).
fn push_i64(
    word: &mut [u8; WORD_BUF],
    mask: &mut [bool; WORD_BUF],
    wlen: &mut usize,
    v: i64,
    quoted: bool,
) -> Result<(), &'static str> {
    if v < 0 {
        word_push(word, mask, wlen, b'-', quoted)?;
    }
    let mut mag = if v < 0 {
        v.wrapping_neg() as u64
    } else {
        v as u64
    };
    if mag == 0 {
        return word_push(word, mask, wlen, b'0', quoted);
    }
    let mut digits = [0u8; 20];
    let mut k = digits.len();
    while mag > 0 {
        k -= 1;
        digits[k] = b'0' + (mag % 10) as u8;
        mag /= 10;
    }
    while k < digits.len() {
        word_push(word, mask, wlen, digits[k], quoted)?;
        k += 1;
    }
    Ok(())
}

fn pos_count() -> usize {
    cur_pos().argc as usize
}

/// Copy `$0`/`$1`..`$9` into `out` for arithmetic numeric conversion. The
/// frame is COPIED first: `cur_pos` borrows a static that this caller may
/// itself be expanding out of.
fn pos_value_to(idx: usize, out: &mut [u8; POS_ARG_MAX]) -> usize {
    let f = *cur_pos();
    if idx == 0 {
        let n = f.name_len as usize;
        out[..n].copy_from_slice(&f.name[..n]);
        return n;
    }
    if idx <= POS_MAX && idx <= f.n as usize {
        let len = f.lens[idx - 1] as usize;
        out[..len].copy_from_slice(&f.vals[idx - 1][..len]);
        return len;
    }
    0
}

/// Push every parameter of the current frame separated by `sep` (used by
/// `$@`/`$*` outside field-splitting contexts). Returns the number of
/// parameters pushed (0 for an empty frame).
fn push_all_positional(
    word: &mut [u8; WORD_BUF],
    mask: &mut [bool; WORD_BUF],
    wlen: &mut usize,
    sep: u8,
    quoted: bool,
) -> Result<usize, &'static str> {
    let f = *cur_pos();
    let count = f.n as usize;
    let mut k = 0usize;
    while k < count {
        if k > 0 {
            word_push(word, mask, wlen, sep, quoted)?;
        }
        let len = f.lens[k] as usize;
        let mut m = 0usize;
        while m < len {
            word_push(word, mask, wlen, f.vals[k][m], quoted)?;
            m += 1;
        }
        k += 1;
    }
    Ok(count)
}

/// Push `$0` (the script/`sh -c` name or function name), or `$1`..`$9`
/// (empty when absent). Same copy-first rule as `pos_value_to`.
fn push_positional(
    word: &mut [u8; WORD_BUF],
    mask: &mut [bool; WORD_BUF],
    wlen: &mut usize,
    idx: usize,
    quoted: bool,
) -> Result<(), &'static str> {
    let f = *cur_pos();
    if idx == 0 {
        let n = f.name_len as usize;
        for k in 0..n {
            word_push(word, mask, wlen, f.name[k], quoted)?;
        }
        return Ok(());
    }
    if idx <= POS_MAX && idx <= f.n as usize {
        let len = f.lens[idx - 1] as usize;
        for k in 0..len {
            word_push(word, mask, wlen, f.vals[idx - 1][k], quoted)?;
        }
    }
    Ok(())
}

/// Find the end of `$((...))` starting at `start` (the `$`); nested parens
/// inside the expression are counted, and the final two `)` close it.
fn arith_end(cmd: &[u8], start: usize) -> Result<usize, &'static str> {
    let mut i = start + 3;
    let mut depth = 0usize;
    while i < cmd.len() {
        match cmd[i] {
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                if depth > 0 {
                    depth -= 1;
                    i += 1;
                } else if i + 1 < cmd.len() && cmd[i + 1] == b')' {
                    return Ok(i + 2);
                } else {
                    return Err("arithmetic: missing '))'\n");
                }
            }
            _ => i += 1,
        }
    }
    Err("arithmetic: missing '))'\n")
}

struct Arith<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> Arith<'a> {
    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\r' | b'\n') {
            self.i += 1;
        }
    }

    fn parse(mut self) -> Result<i64, &'static str> {
        self.ws();
        if self.i >= self.s.len() {
            return Err("arithmetic: syntax error\n");
        }
        let v = self.parse_or()?;
        self.ws();
        if self.i != self.s.len() {
            return Err("arithmetic: syntax error\n");
        }
        Ok(v)
    }

    fn parse_or(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_and()?;
        loop {
            self.ws();
            if self.i + 1 < self.s.len() && self.s[self.i] == b'|' && self.s[self.i + 1] == b'|' {
                self.i += 2;
                let r = self.parse_and()?;
                v = if v != 0 || r != 0 { 1 } else { 0 };
            } else {
                break;
            }
        }
        Ok(v)
    }

    fn parse_and(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_bit_or()?;
        loop {
            self.ws();
            if self.i + 1 < self.s.len() && self.s[self.i] == b'&' && self.s[self.i + 1] == b'&' {
                self.i += 2;
                let r = self.parse_bit_or()?;
                v = if v != 0 && r != 0 { 1 } else { 0 };
            } else {
                break;
            }
        }
        Ok(v)
    }

    fn parse_bit_or(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_bit_xor()?;
        loop {
            self.ws();
            if self.i < self.s.len()
                && self.s[self.i] == b'|'
                && !(self.i + 1 < self.s.len() && self.s[self.i + 1] == b'|')
            {
                self.i += 1;
                let r = self.parse_bit_xor()?;
                v |= r;
            } else {
                break;
            }
        }
        Ok(v)
    }

    fn parse_bit_xor(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_bit_and()?;
        loop {
            self.ws();
            if self.i < self.s.len() && self.s[self.i] == b'^' {
                self.i += 1;
                let r = self.parse_bit_and()?;
                v ^= r;
            } else {
                break;
            }
        }
        Ok(v)
    }

    fn parse_bit_and(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_equality()?;
        loop {
            self.ws();
            if self.i < self.s.len()
                && self.s[self.i] == b'&'
                && !(self.i + 1 < self.s.len() && self.s[self.i + 1] == b'&')
            {
                self.i += 1;
                let r = self.parse_equality()?;
                v &= r;
            } else {
                break;
            }
        }
        Ok(v)
    }

    fn parse_equality(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_relational()?;
        loop {
            self.ws();
            if self.i + 1 < self.s.len() && self.s[self.i] == b'=' && self.s[self.i + 1] == b'=' {
                self.i += 2;
                let r = self.parse_relational()?;
                v = if v == r { 1 } else { 0 };
            } else if self.i + 1 < self.s.len()
                && self.s[self.i] == b'!'
                && self.s[self.i + 1] == b'='
            {
                self.i += 2;
                let r = self.parse_relational()?;
                v = if v != r { 1 } else { 0 };
            } else {
                break;
            }
        }
        Ok(v)
    }

    fn parse_relational(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_shift()?;
        loop {
            self.ws();
            let op;
            if self.i + 1 < self.s.len() && self.s[self.i] == b'<' && self.s[self.i + 1] == b'=' {
                op = 1;
                self.i += 2;
            } else if self.i + 1 < self.s.len()
                && self.s[self.i] == b'>'
                && self.s[self.i + 1] == b'='
            {
                op = 2;
                self.i += 2;
            } else if self.i < self.s.len() && self.s[self.i] == b'<' {
                op = 3;
                self.i += 1;
            } else if self.i < self.s.len() && self.s[self.i] == b'>' {
                op = 4;
                self.i += 1;
            } else {
                break;
            }
            let r = self.parse_shift()?;
            v = match op {
                1 => (v <= r) as i64,
                2 => (v >= r) as i64,
                3 => (v < r) as i64,
                _ => (v > r) as i64,
            };
        }
        Ok(v)
    }

    fn parse_shift(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_additive()?;
        loop {
            self.ws();
            if self.i + 1 < self.s.len() && self.s[self.i] == b'<' && self.s[self.i + 1] == b'<' {
                self.i += 2;
                let r = self.parse_additive()?;
                v = v.wrapping_shl(r as u32);
            } else if self.i + 1 < self.s.len()
                && self.s[self.i] == b'>'
                && self.s[self.i + 1] == b'>'
            {
                self.i += 2;
                let r = self.parse_additive()?;
                v = v.wrapping_shr(r as u32);
            } else {
                break;
            }
        }
        Ok(v)
    }

    fn parse_additive(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_multiplicative()?;
        loop {
            self.ws();
            if self.i < self.s.len() && self.s[self.i] == b'+' {
                self.i += 1;
                let r = self.parse_multiplicative()?;
                v = v.wrapping_add(r);
            } else if self.i < self.s.len() && self.s[self.i] == b'-' {
                self.i += 1;
                let r = self.parse_multiplicative()?;
                v = v.wrapping_sub(r);
            } else {
                break;
            }
        }
        Ok(v)
    }

    fn parse_multiplicative(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_unary()?;
        loop {
            self.ws();
            if self.i >= self.s.len() {
                break;
            }
            let op = self.s[self.i];
            if op != b'*' && op != b'/' && op != b'%' {
                break;
            }
            self.i += 1;
            let r = self.parse_unary()?;
            if op == b'*' {
                v = v.wrapping_mul(r);
            } else if op == b'/' {
                if r == 0 {
                    return Err("arithmetic: division by zero\n");
                }
                v = v.wrapping_div(r);
            } else {
                if r == 0 {
                    return Err("arithmetic: modulo by zero\n");
                }
                v = v.wrapping_rem(r);
            }
        }
        Ok(v)
    }

    fn parse_unary(&mut self) -> Result<i64, &'static str> {
        self.ws();
        if self.i < self.s.len() {
            match self.s[self.i] {
                b'+' => {
                    self.i += 1;
                    return self.parse_unary();
                }
                b'-' => {
                    self.i += 1;
                    return Ok(self.parse_unary()?.wrapping_neg());
                }
                b'!' => {
                    self.i += 1;
                    return Ok(if self.parse_unary()? == 0 { 1 } else { 0 });
                }
                _ => {}
            }
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<i64, &'static str> {
        self.ws();
        if self.i >= self.s.len() {
            return Err("arithmetic: syntax error\n");
        }
        let b = self.s[self.i];
        if b == b'(' {
            self.i += 1;
            let v = self.parse_or()?;
            self.ws();
            if self.i >= self.s.len() || self.s[self.i] != b')' {
                return Err("arithmetic: syntax error\n");
            }
            self.i += 1;
            return Ok(v);
        }
        if b.is_ascii_digit() {
            let mut v: u64 = 0;
            while self.i < self.s.len() && self.s[self.i].is_ascii_digit() {
                v = v
                    .wrapping_mul(10)
                    .wrapping_add((self.s[self.i] - b'0') as u64);
                self.i += 1;
            }
            return Ok(v as i64);
        }
        if b == b'$' || b.is_ascii_alphabetic() || b == b'_' {
            if b == b'$' {
                self.i += 1;
                if self.i >= self.s.len() {
                    return Err("arithmetic: syntax error\n");
                }
                if self.s[self.i] == b'?' {
                    self.i += 1;
                    return Ok(status() as i64);
                }
                if self.s[self.i] == b'#' {
                    self.i += 1;
                    return Ok(pos_count() as i64);
                }
                if self.s[self.i].is_ascii_digit() {
                    let idx = (self.s[self.i] - b'0') as usize;
                    self.i += 1;
                    let mut out = [0u8; POS_ARG_MAX];
                    let n = pos_value_to(idx, &mut out);
                    if n == 0 {
                        return Ok(0);
                    }
                    return match parse_i64_strict(&out[..n]) {
                        Some(v) => Ok(v),
                        None => Err("arithmetic: invalid variable value\n"),
                    };
                }
            }
            if self.i >= self.s.len()
                || !(self.s[self.i].is_ascii_alphabetic() || self.s[self.i] == b'_')
            {
                return Err("arithmetic: syntax error\n");
            }
            let start = self.i;
            while self.i < self.s.len()
                && (self.s[self.i].is_ascii_alphanumeric() || self.s[self.i] == b'_')
            {
                self.i += 1;
            }
            let name = &self.s[start..self.i];
            if name.len() > VAR_NAME_MAX {
                return Err("arithmetic: variable name too long\n");
            }
            let mut val = [0u8; VAR_VALUE_MAX];
            let n = var_value(name, &mut val);
            if n == 0 {
                return Ok(0);
            }
            return match parse_i64_strict(&val[..n]) {
                Some(v) => Ok(v),
                None => Err("arithmetic: invalid variable value\n"),
            };
        }
        Err("arithmetic: syntax error\n")
    }
}

fn eval_arith(expr: &[u8]) -> Result<i64, &'static str> {
    Arith { s: expr, i: 0 }.parse()
}

/// Find the end of `$(...)` starting at `start` (the `$`); respects single
/// and double quotes, backslash escapes and nested parentheses. Returns the
/// index one past the closing `)`.
fn subst_end(cmd: &[u8], start: usize) -> Result<usize, &'static str> {
    let mut i = start + 2;
    let mut depth = 1usize;
    let mut single = false;
    let mut double = false;
    while i < cmd.len() {
        let b = cmd[i];
        if single {
            if b == b'\'' {
                single = false;
            }
            i += 1;
            continue;
        }
        if double {
            if b == b'\\' && i + 1 < cmd.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => {
                single = true;
                i += 1;
            }
            b'"' => {
                double = true;
                i += 1;
            }
            b'\\' => {
                i += if i + 1 < cmd.len() { 2 } else { 1 };
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return Ok(i);
                }
            }
            _ => i += 1,
        }
    }
    Err("syntax error: missing ')'\n")
}

/// Expand `$?`, `$!`, `$NAME`, `${NAME}`, `$((...))` and `$(...)` at
/// `cmd[i] == b'$'`; returns the new index.
fn expand_dollar(
    cmd: &[u8],
    i: usize,
    word: &mut [u8; WORD_BUF],
    mask: &mut [bool; WORD_BUF],
    wlen: &mut usize,
    quoted: bool,
    started: &mut bool,
) -> Result<usize, &'static str> {
    let mut j = i + 1;
    if j < cmd.len() && cmd[j] == b'?' {
        *started = true;
        let mut digits = [0u8; 20];
        let mut v = status();
        let mut k = digits.len();
        loop {
            k -= 1;
            digits[k] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        while k < digits.len() {
            word_push(word, mask, wlen, digits[k], quoted)?;
            k += 1;
        }
        return Ok(j + 1);
    }
    if j < cmd.len() && cmd[j] == b'!' {
        *started = true;
        push_i64(word, mask, wlen, last_bg_pid() as i64, quoted)?;
        return Ok(j + 1);
    }
    if j < cmd.len() && cmd[j] == b'#' {
        *started = true;
        let count = pos_count() as i64;
        push_i64(word, mask, wlen, count, quoted)?;
        return Ok(j + 1);
    }
    if j < cmd.len() && cmd[j].is_ascii_digit() {
        *started = true;
        let idx = (cmd[j] - b'0') as usize;
        push_positional(word, mask, wlen, idx, quoted)?;
        return Ok(j + 1);
    }
    if j < cmd.len() && (cmd[j] == b'@' || cmd[j] == b'*') {
        // `$@`/`$*` both join with a blank into ONE field here; the
        // splitting form of `$@` (one field per parameter) is applied by
        // `tokenize`, which calls `split_positional` instead.
        *started = true;
        let n = push_all_positional(word, mask, wlen, b' ', quoted)?;
        if n == 0 {
            *started = false;
        }
        return Ok(j + 1);
    }
    if j + 1 < cmd.len() && cmd[j] == b'(' && cmd[j + 1] == b'(' {
        *started = true;
        let end = arith_end(cmd, i)?;
        let v = eval_arith(&cmd[j + 2..end - 2])?;
        push_i64(word, mask, wlen, v, quoted)?;
        return Ok(end);
    }
    if j < cmd.len() && cmd[j] == b'(' {
        if subst_depth() >= MAX_SUBST_DEPTH {
            return Err("command substitution: too deeply nested\n");
        }
        let end = subst_end(cmd, i)?;
        let inner = &cmd[j + 1..end - 1];
        let mut out = [0u8; SUBST_MAX];
        let (n, st) = capture_command_subst(inner, &mut out)?;
        set_subst_status(st);
        *started = true;
        let mut k = 0;
        while k < n {
            word_push(word, mask, wlen, out[k], quoted)?;
            k += 1;
        }
        return Ok(end);
    }
    let mut name = [0u8; VAR_NAME_MAX];
    let mut nlen = 0usize;
    if j < cmd.len() && cmd[j] == b'{' {
        j += 1;
        while j < cmd.len() && cmd[j] != b'}' {
            if nlen == VAR_NAME_MAX {
                return Err("variable name too long\n");
            }
            name[nlen] = cmd[j];
            nlen += 1;
            j += 1;
        }
        if j == cmd.len() {
            return Err("syntax error\n");
        }
        if nlen == 1 && name[0] == b'#' {
            *started = true;
            let count = pos_count() as i64;
            push_i64(word, mask, wlen, count, quoted)?;
            return Ok(j + 1);
        }
        if nlen == 1 && name[0].is_ascii_digit() {
            *started = true;
            push_positional(word, mask, wlen, (name[0] - b'0') as usize, quoted)?;
            return Ok(j + 1);
        }
        if nlen == 1 && (name[0] == b'@' || name[0] == b'*') {
            *started = true;
            let n = push_all_positional(word, mask, wlen, b' ', quoted)?;
            if n == 0 {
                *started = false;
            }
            return Ok(j + 1);
        }
        if !valid_var_name(&name[..nlen]) {
            return Err("bad variable name\n");
        }
        j += 1;
    } else {
        if j >= cmd.len() || !(cmd[j].is_ascii_alphabetic() || cmd[j] == b'_') {
            word_push(word, mask, wlen, b'$', quoted)?;
            *started = true;
            return Ok(i + 1);
        }
        while j < cmd.len()
            && (cmd[j].is_ascii_alphanumeric() || cmd[j] == b'_')
            && nlen < VAR_NAME_MAX
        {
            name[nlen] = cmd[j];
            nlen += 1;
            j += 1;
        }
        if nlen == VAR_NAME_MAX
            && j < cmd.len()
            && (cmd[j].is_ascii_alphanumeric() || cmd[j] == b'_')
        {
            return Err("variable name too long\n");
        }
    }
    *started = true;
    let mut value = [0u8; VAR_VALUE_MAX];
    let n = var_value(&name[..nlen], &mut value);
    if n == 0 && set_u() {
        // `set -u`: an undefined variable is an error (positional parameters
        // are exempt: `$1` beyond `$#` expands empty as before).
        return Err("unset variable\n");
    }
    let mut k = 0;
    while k < n {
        word_push(word, mask, wlen, value[k], quoted)?;
        k += 1;
    }
    Ok(j)
}

/// Shell diagnostics: stdout in the normal shell (historical behavior) and
/// stderr inside `$(...)` children (so stdout capture only sees command
/// output and stderr passes through).
fn err_write(bytes: &[u8]) {
    if diag_stderr() {
        write_all(STDERR_FILENO, bytes);
    } else {
        write_all(STDOUT_FILENO, bytes);
    }
}

fn err_puts(s: &str) {
    err_write(s.as_bytes());
}

fn err_write_status(status: u64) {
    if status == STATUS_UNKNOWN {
        err_write(b"?");
        return;
    }
    let mut digits = [0u8; 20];
    let mut v = status;
    let mut k = digits.len();
    loop {
        k -= 1;
        digits[k] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    err_write(&digits[k..]);
}

/// `sh: <word>: <msg>` in one go (the word can be up to `MAX_LINE` bytes, more
/// than a `Line` holds, so it is written in pieces).
fn report(word: &[u8], msg: &str) {
    err_write(b"sh: ");
    err_write(word);
    err_write(b": ");
    err_puts(msg);
}

/// `sh: <cmd>: <arg>: <msg>` in pieces (see `report`).
fn report_arg(cmd: &[u8], arg: &[u8], msg: &str) {
    err_write(b"sh: ");
    err_write(cmd);
    err_write(b": ");
    err_write(arg);
    err_write(b": ");
    err_puts(msg);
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
const RD_IN: u8 = 1;
const RD_OUT: u8 = 2;
const RD_ERR: u8 = 3;
const RD_DUP: u8 = 4;
/// `<< TAG`: consumed as a redirection; the data is ALREADY on fd 0 (the
/// executor fed it through a pipe before `run_command`), so both the open
/// and apply passes skip it.
const RD_HEREDOC_OP: u8 = 5;

#[derive(Clone, Copy)]
struct RedirOp {
    kind: u8,
    stage: u8,
    tok: u16,
    append: bool,
    /// For RD_DUP: target descriptor and source descriptor (0/1/2).
    dst: u8,
    src: u8,
}

const NO_REDIR: RedirOp = RedirOp {
    kind: 0,
    stage: 0,
    tok: 0,
    append: false,
    dst: 0,
    src: 0,
};

struct Pipeline {
    stages: usize,
    /// Token indices of all words, stage after stage.
    words: [usize; MAX_TOK],
    /// First entry and length of each stage in `words`.
    first: [usize; MAX_STAGES],
    len: [usize; MAX_STAGES],
    /// Redirections in source order, so `2>&1 >file` and `>file 2>&1`
    /// behave differently as in a POSIX shell.
    nred: usize,
    red: [RedirOp; MAX_REDIRS],
}

fn is_op(t: &[u8]) -> bool {
    t == b"|"
        || t == b"<"
        || t == b"<<"
        || t == b">"
        || t == b">>"
        || t == b"2>"
        || t == b"2>>"
        || t == b">&"
        || t == b"1>&"
        || t == b"2>&"
}

/// Parse tokens into stages and redirections. `Err` carries the message after
/// `sh: `.
fn parse(
    buf: &[u8; TOK_BUF],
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
        nred: 0,
        red: [NO_REDIR; MAX_REDIRS],
    };
    let mut nwords = 0;
    let mut in_seen = false;
    let mut out_seen = false;
    let mut out_stage = 0usize;
    let mut err_seen = [false; MAX_STAGES];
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
        } else if t == b"<"
            || t == b"<<"
            || t == b">"
            || t == b">>"
            || t == b"2>"
            || t == b"2>>"
            || t == b">&"
            || t == b"1>&"
            || t == b"2>&"
        {
            if i + 1 >= ntok || is_op(tok(i + 1)) {
                if t == b">&" || t == b"1>&" || t == b"2>&" {
                    return Err("syntax error: missing redirection target\n");
                }
                return Err("syntax error\n");
            }
            if p.nred == MAX_REDIRS {
                return Err("too many redirections\n");
            }
            if t == b">&" || t == b"1>&" || t == b"2>&" {
                i += 1;
                let target = tok(i);
                let src = match target {
                    b"0" => 0u8,
                    b"1" => 1u8,
                    b"2" => 2u8,
                    _ => return Err("syntax error: bad file descriptor\n"),
                };
                let dst = if t == b"2>&" { 2u8 } else { 1u8 };
                p.red[p.nred] = RedirOp {
                    kind: RD_DUP,
                    stage: (p.stages - 1) as u8,
                    tok: 0,
                    append: false,
                    dst,
                    src,
                };
                p.nred += 1;
                i += 1;
                continue;
            }
            i += 1;
            if ends[i] == starts[i] {
                return Err("empty redirection target\n");
            }
            if t == b"<" {
                if p.stages != 1 || in_seen {
                    return Err("syntax error\n");
                }
                in_seen = true;
                p.red[p.nred] = RedirOp {
                    kind: RD_IN,
                    stage: 0,
                    tok: i as u16,
                    append: false,
                    dst: 0,
                    src: 0,
                };
                p.nred += 1;
            } else if t == b"<<" {
                // Here-document: the tag word is consumed as the target (the
                // body was resolved by the compound path; fd 0 is already
                // the stream when run through `run_command_hdoc`).
                if p.stages != 1 || in_seen {
                    return Err("syntax error\n");
                }
                in_seen = true;
                p.red[p.nred] = RedirOp {
                    kind: RD_HEREDOC_OP,
                    stage: 0,
                    tok: i as u16,
                    append: false,
                    dst: 0,
                    src: 0,
                };
                p.nred += 1;
            } else if t == b">" || t == b">>" {
                if out_seen {
                    return Err("syntax error\n");
                }
                out_seen = true;
                out_stage = p.stages;
                p.red[p.nred] = RedirOp {
                    kind: RD_OUT,
                    stage: (p.stages - 1) as u8,
                    tok: i as u16,
                    append: t == b">>",
                    dst: 1,
                    src: 0,
                };
                p.nred += 1;
            } else {
                let stage = p.stages - 1;
                if err_seen[stage] {
                    return Err("syntax error\n");
                }
                err_seen[stage] = true;
                p.red[p.nred] = RedirOp {
                    kind: RD_ERR,
                    stage: stage as u8,
                    tok: i as u16,
                    append: t == b"2>>",
                    dst: 2,
                    src: 0,
                };
                p.nred += 1;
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
    if out_seen && out_stage != p.stages {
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
/// word is searched in the exported `PATH` (':'-separated directories; empty
/// entries are skipped, no `.` interpretation) when it is set and non-empty,
/// otherwise in the historical `/`, `/bin/` order (`.elf` is appended unless
/// the word already ends in it). `None` when nothing matches.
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
    if let Some(len) = path_search(word, ext, out) {
        return Some(len);
    }
    // The default when `PATH` is unset or nothing matched: the historical
    // `/`, `/bin/` order.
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

/// Search the exported `PATH` for `word` (no `/`): each ':'-separated entry
/// becomes `<dir>[/]word[.elf]`. Empty entries are skipped and an entry that
/// cannot fit `PATH_BUF` is skipped. `Some(n)` when a file was found (the
/// path in `out`, NUL at `out[n]`).
fn path_search(word: &[u8], ext: bool, out: &mut [u8; PATH_BUF]) -> Option<usize> {
    let mut pathval = [0u8; VAR_VALUE_MAX];
    let plen = var_value(b"PATH", &mut pathval);
    if plen == 0 {
        return None;
    }
    let path = &pathval[..plen];
    let mut seg = 0usize;
    while seg <= path.len() {
        let end = path[seg..]
            .iter()
            .position(|&b| b == b':')
            .map(|i| seg + i)
            .unwrap_or(path.len());
        let dir = &path[seg..end];
        seg = end + 1;
        if dir.is_empty() {
            continue;
        }
        let mut n = 0usize;
        put(out, &mut n, dir);
        if dir[dir.len() - 1] != b'/' && n < PATH_BUF {
            out[n] = b'/';
            n += 1;
        }
        if n + word.len() + 5 >= PATH_BUF {
            continue;
        }
        put(out, &mut n, word);
        if !ext {
            put(out, &mut n, b".elf");
        }
        out[n] = 0;
        if is_file(out, n) {
            return Some(n);
        }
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

/// Open redirection files (one fd per file op, in source order) before
/// anything is spawned. Every opened fd is marked FD_CLOEXEC.
struct Redirs {
    fd: [i64; MAX_REDIRS],
}

fn close_redirs(r: &mut Redirs) {
    let mut k = 0;
    while k < MAX_REDIRS {
        close_opt(r.fd[k]);
        r.fd[k] = -1;
        k += 1;
    }
}

/// Open the redirection files of `p` (before anything is spawned). Prints
/// `sh: <file>: cannot open` and returns `None` on failure (closing any fd
/// already opened); otherwise the opened fds (-1 = none/dup op).
fn open_redirs(
    buf: &[u8; TOK_BUF],
    starts: &[usize; MAX_TOK],
    ends: &[usize; MAX_TOK],
    p: &Pipeline,
) -> Option<Redirs> {
    // SAFETY (both): tokenization wrote a NUL at `ends[i]` and words hold no NUL.
    let name = |i: usize| unsafe { CStr::from_bytes_with_nul_unchecked(&buf[starts[i]..=ends[i]]) };
    let mut r = Redirs {
        fd: [-1; MAX_REDIRS],
    };
    let mut k = 0;
    while k < p.nred {
        let op = p.red[k];
        let flags = match op.kind {
            RD_IN => O_RDONLY | O_CLOEXEC,
            RD_OUT | RD_ERR => {
                let mode = if op.append { O_APPEND } else { O_TRUNC };
                O_WRONLY | O_CREAT | mode | O_CLOEXEC
            }
            _ => {
                // RD_DUP needs no fd; RD_HEREDOC_OP's stream is already on
                // fd 0.
                k += 1;
                continue;
            }
        };
        let t = op.tok as usize;
        let fd = open_cstr(name(t), flags);
        if fd < 0 {
            close_redirs(&mut r);
            report(name(t).to_bytes(), "cannot open\n");
            return None;
        }
        r.fd[k] = fd;
        k += 1;
    }
    Some(r)
}

/// Save `fd` with FD_CLOEXEC; -1 on failure.
fn save_fd(fd: u64) -> i64 {
    let saved = dup(fd);
    if saved >= 0 {
        set_cloexec(saved as u64, true);
    }
    saved
}

fn restore_redir(saved: i64, dst: u64) {
    if saved >= 0 {
        dup2(saved as u64, dst);
        close(saved as u64);
    }
}

/// Apply the base pipe descriptors then this stage's redirections in source
/// order. Duplication ops copy the *current* descriptor, so `2>&1 >file` and
/// `>file 2>&1` differ as in a POSIX shell.
fn apply_stage_redirs(p: &Pipeline, red: &Redirs, stage: usize, in_src: i64, out_src: i64) {
    if in_src >= 0 {
        dup2(in_src as u64, STDIN_FILENO);
    }
    if out_src >= 0 {
        dup2(out_src as u64, STDOUT_FILENO);
    }
    let mut k = 0;
    while k < p.nred {
        let op = p.red[k];
        if op.stage as usize == stage {
            match op.kind {
                RD_IN => {
                    if red.fd[k] >= 0 {
                        dup2(red.fd[k] as u64, STDIN_FILENO);
                    }
                }
                RD_OUT => {
                    if red.fd[k] >= 0 {
                        dup2(red.fd[k] as u64, STDOUT_FILENO);
                    }
                }
                RD_ERR => {
                    if red.fd[k] >= 0 {
                        dup2(red.fd[k] as u64, STDERR_FILENO);
                    }
                }
                RD_DUP => {
                    let _ = dup2(op.src as u64, op.dst as u64);
                }
                _ => {}
            }
        }
        k += 1;
    }
}

fn test_is_binop(op: &[u8]) -> bool {
    matches!(
        op,
        b"=" | b"!=" | b"-eq" | b"-ne" | b"-lt" | b"-le" | b"-gt" | b"-ge"
    )
}

fn test_binop(op: &[u8], l: &[u8], r: &[u8]) -> Result<bool, &'static str> {
    if op == b"=" {
        return Ok(l == r);
    }
    if op == b"!=" {
        return Ok(l != r);
    }
    let a = parse_i64_strict(l).ok_or("invalid number\n")?;
    let b = parse_i64_strict(r).ok_or("invalid number\n")?;
    Ok(match op {
        b"-eq" => a == b,
        b"-ne" => a != b,
        b"-lt" => a < b,
        b"-le" => a <= b,
        b"-gt" => a > b,
        b"-ge" => a >= b,
        _ => return Err("syntax error\n"),
    })
}

struct TestParser<'a> {
    args: &'a [&'a CStr],
    pos: usize,
    depth: u8,
}

impl<'a> TestParser<'a> {
    fn peek(&self) -> Option<&'a [u8]> {
        self.args.get(self.pos).map(|a| a.to_bytes())
    }

    fn parse_or(&mut self) -> Result<bool, &'static str> {
        let mut v = self.parse_and()?;
        loop {
            if self.peek() != Some(b"-o") {
                break;
            }
            self.pos += 1;
            let r = self.parse_and()?;
            v = v || r;
        }
        Ok(v)
    }

    fn parse_and(&mut self) -> Result<bool, &'static str> {
        let mut v = self.parse_not()?;
        loop {
            if self.peek() != Some(b"-a") {
                break;
            }
            self.pos += 1;
            let r = self.parse_not()?;
            v = v && r;
        }
        Ok(v)
    }

    fn parse_not(&mut self) -> Result<bool, &'static str> {
        if self.depth >= MAX_TEST_DEPTH {
            return Err("too deeply nested\n");
        }
        if self.peek() == Some(b"!") {
            self.pos += 1;
            if self.pos >= self.args.len() {
                return Err("missing argument\n");
            }
            return Ok(!self.parse_not()?);
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<bool, &'static str> {
        if self.depth >= MAX_TEST_DEPTH {
            return Err("too deeply nested\n");
        }
        let Some(t) = self.peek() else {
            return Err("missing argument\n");
        };
        if t == b"(" {
            self.pos += 1;
            let mut sub = TestParser {
                args: self.args,
                pos: self.pos,
                depth: self.depth + 1,
            };
            let v = sub.parse_or()?;
            if sub.peek() != Some(b")") {
                return Err("missing ')'\n");
            }
            self.pos = sub.pos + 1;
            return Ok(v);
        }
        if t == b")" {
            return Err("unexpected ')'\n");
        }
        if matches!(t, b"-z" | b"-n" | b"-e" | b"-f" | b"-d" | b"-s") {
            let op = t;
            self.pos += 1;
            let Some(arg) = self.args.get(self.pos) else {
                return Err("missing argument\n");
            };
            self.pos += 1;
            let bytes = arg.to_bytes();
            let v = match op {
                b"-z" => bytes.is_empty(),
                b"-n" => !bytes.is_empty(),
                b"-e" | b"-f" | b"-d" | b"-s" => {
                    let mut st = Stat { size: 0, kind: 0 };
                    let ok = stat(arg, &mut st) == 0;
                    match op {
                        b"-e" => ok,
                        b"-f" => ok && st.kind == KIND_FILE as u64,
                        b"-d" => ok && st.kind == KIND_DIR as u64,
                        _ => ok && st.size > 0,
                    }
                }
                _ => false,
            };
            return Ok(v);
        }
        let left = self.args[self.pos];
        self.pos += 1;
        let lb = left.to_bytes();
        if let Some(op) = self.peek() {
            if test_is_binop(op) {
                self.pos += 1;
                let Some(right) = self.args.get(self.pos) else {
                    return Err("missing argument\n");
                };
                self.pos += 1;
                return test_binop(op, lb, right.to_bytes());
            }
        }
        Ok(!lb.is_empty())
    }
}

fn run_test(argv: &[&CStr], bracket: bool) -> u64 {
    let args: &[&CStr] = if bracket {
        if argv.len() < 2 || argv[argv.len() - 1].to_bytes() != b"]" {
            err_write(b"sh: test: ");
            err_puts("missing ']'\n");
            return 2;
        }
        &argv[1..argv.len() - 1]
    } else {
        &argv[1..]
    };
    if args.is_empty() {
        return 1;
    }
    if args.len() == 1 {
        return if !args[0].to_bytes().is_empty() { 0 } else { 1 };
    }
    let mut p = TestParser {
        args,
        pos: 0,
        depth: 0,
    };
    match p.parse_or() {
        Ok(v) if p.pos == args.len() => {
            if v {
                0
            } else {
                1
            }
        }
        Ok(_) => {
            err_write(b"sh: test: ");
            err_puts("syntax error\n");
            2
        }
        Err(msg) => {
            err_write(b"sh: test: ");
            err_puts(msg);
            2
        }
    }
}

/// Run builtin `argv` (with stdout possibly redirected by the caller) and
/// return its status for `$?`.
fn run_builtin(argv: &[&CStr]) -> u64 {
    let cmd = argv[0].to_bytes();
    let argc = argv.len();
    let mut ret = 0u64;
    if cmd == b"exit" {
        if argc == 1 {
            sh_quit(0);
        }
        match parse_u64(argv[1].to_bytes()) {
            Some(code) if argc == 2 => sh_quit(code),
            _ => {
                err_puts("sh: exit: numeric argument required\n");
                ret = 1;
            }
        }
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
    } else if cmd == b"clear" {
        // ED 2 homes the cursor in the console VT (kcore::vt) and matches the
        // kernel shell/editor clear; no external clear.elf is needed.
        write_all(STDOUT_FILENO, b"\x1b[2J");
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
        } else {
            ret = 1;
        }
    } else if cmd == b"cd" {
        if argc > 2 {
            report(b"cd", "too many arguments\n");
            ret = 1;
        } else if argc == 2 {
            if chdir(argv[1]) < 0 {
                report_arg(b"cd", argv[1].to_bytes(), "not found\n");
                ret = 1;
            }
        } else {
            // No argument: `$HOME` when set (a plain or exported variable),
            // otherwise the historical `/`.
            let mut home = [0u8; VAR_VALUE_MAX];
            let n = var_value(b"HOME", &mut home);
            if n == 0 {
                if chdir(c"/") < 0 {
                    ret = 1;
                }
            } else {
                let mut dirbuf = [0u8; VAR_VALUE_MAX + 1];
                dirbuf[..n].copy_from_slice(&home[..n]);
                // SAFETY: `dirbuf` is NUL-terminated by the zero fill.
                let dir = unsafe { CStr::from_bytes_with_nul_unchecked(&dirbuf[..=n]) };
                if chdir(dir) < 0 {
                    report_arg(b"cd", &home[..n], "not found\n");
                    ret = 1;
                }
            }
        }
    } else if cmd == b"export" {
        // `export NAME[=value] ...`: mark exported and push the value to the
        // environment (an existing shell variable keeps its value; a bare
        // name that does not exist becomes an empty exported variable).
        if argc == 1 {
            err_puts("usage: export NAME[=value]...\n");
            ret = 2;
        } else {
            let mut i = 1;
            while i < argc {
                let a = argv[i].to_bytes();
                let (name, value) = match assignment_parts(a) {
                    Some((n, v)) => (n.to_vec(), v),
                    None => (a.to_vec(), &b""[..]),
                };
                if !valid_var_name(&name) || name.len() > VAR_NAME_MAX {
                    report_arg(cmd, a, "bad variable name\n");
                    ret = 1;
                    i += 1;
                    continue;
                }
                let assigned = value.is_empty() || set_var(&name, value);
                if !assigned || !export_var(&name) {
                    report_arg(cmd, a, "cannot assign variable\n");
                    ret = 1;
                }
                i += 1;
            }
        }
    } else if cmd == b"read" {
        // `read [-r] VAR...`: one line from fd 0 (cooked tty or a pipe;
        // every caller except the last stage of a pipeline runs in the
        // current shell). Without `-r`, a backslash escapes the next byte
        // and a trailing `\` continues on the next physical line. The words
        // split on blanks; the LAST variable takes the remainder. EOF with
        // no bytes is status 1; a too-long line is an error (1).
        let mut i = 1;
        let mut raw = false;
        while i < argc && argv[i].to_bytes() == b"-r" {
            raw = true;
            i += 1;
        }
        if i >= argc || argc - i > 8 {
            err_puts("usage: read [-r] VAR...\n");
            ret = 2;
        } else {
            let mut names: [&[u8]; 8] = [b""; 8];
            let mut nvars = 0usize;
            while i + nvars < argc {
                names[nvars] = argv[i + nvars].to_bytes();
                if !valid_var_name(names[nvars]) || names[nvars].len() > VAR_NAME_MAX {
                    report_arg(cmd, names[nvars], "bad variable name\n");
                    ret = 1;
                    break;
                }
                nvars += 1;
            }
            if ret == 0 {
                let mut line = [0u8; MAX_LINE];
                let mut len = 0usize;
                let mut eof = false;
                let mut err = false;
                'outer: loop {
                    let mut one = [0u8; 1];
                    let n = read(STDIN_FILENO, &mut one);
                    if n <= 0 {
                        eof = true;
                        break;
                    }
                    match one[0] {
                        b'\n' => break 'outer,
                        b'\\' if !raw => {
                            let mut nxt = [0u8; 1];
                            let m = read(STDIN_FILENO, &mut nxt);
                            if m <= 0 {
                                eof = true;
                                break 'outer;
                            }
                            if nxt[0] == b'\n' {
                                continue 'outer; // line continuation
                            }
                            if len + 1 >= MAX_LINE {
                                err = true;
                                break 'outer;
                            }
                            line[len] = nxt[0];
                            len += 1;
                        }
                        b => {
                            if len + 1 >= MAX_LINE {
                                err = true;
                                break 'outer;
                            }
                            line[len] = b;
                            len += 1;
                        }
                    }
                }
                if err {
                    report(cmd, "line too long\n");
                    ret = 1;
                } else if eof && len == 0 {
                    ret = 1;
                } else {
                    // Split on blanks; the last variable takes the rest.
                    let mut k = 0usize;
                    let mut pos = 0usize;
                    while k < nvars {
                        let is_last = k + 1 == nvars;
                        let mut end = len;
                        if !is_last {
                            while pos < len && matches!(line[pos], b' ' | b'\t') {
                                pos += 1;
                            }
                            end = pos;
                            while end < len && !matches!(line[end], b' ' | b'\t') {
                                end += 1;
                            }
                        }
                        if !set_var(names[k], &line[pos..end]) {
                            report_arg(cmd, names[k], "cannot assign variable\n");
                            ret = 1;
                            break;
                        }
                        pos = end;
                        k += 1;
                    }
                }
            }
        }
    } else if cmd == b"type" {
        // `type NAME...`: builtin, function, PATH resolution or not found.
        if argc == 1 {
            err_puts("usage: type NAME...\n");
            ret = 2;
        } else {
            let mut i = 1;
            while i < argc {
                let a = argv[i].to_bytes();
                if a.is_empty() {
                    report_arg(cmd, a, "not found\n");
                    ret = 1;
                } else if is_builtin(a) || is_special_builtin(a) {
                    Line::new().bytes(a).str(" is a shell builtin\n").flush();
                } else if find_func(a).is_some() {
                    Line::new().bytes(a).str(" is a function\n").flush();
                } else {
                    let mut path = [0u8; PATH_BUF];
                    match find_cmd(a, &mut path) {
                        Some(n) => {
                            Line::new().bytes(a).str(" is ").flush();
                            write_all(STDOUT_FILENO, &path[..n]);
                            write_all(STDOUT_FILENO, b"\n");
                        }
                        None => {
                            report_arg(cmd, a, "not found\n");
                            ret = 1;
                        }
                    }
                }
                i += 1;
            }
        }
    } else if cmd == b"local" {
        // `local NAME[=value]...`: save the caller's variable and assign the
        // local one; restored by `run_function` on every exit. Only valid
        // inside a function.
        if func_depth() == 0 {
            report(cmd, "not in a function\n");
            ret = 1;
        } else if argc == 1 {
            err_puts("usage: local NAME[=value]...\n");
            ret = 2;
        } else {
            let frame = locals_frame(func_depth() - 1);
            let mut i = 1;
            while i < argc {
                let a = argv[i].to_bytes();
                let (name, value) = match assignment_parts(a) {
                    Some((n, v)) => (n, v),
                    None => (a, &b""[..]),
                };
                if !valid_var_name(name) || name.len() > VAR_NAME_MAX {
                    report_arg(cmd, a, "bad variable name\n");
                    ret = 1;
                    i += 1;
                    continue;
                }
                // Find a save slot for this name (the same `local` twice in
                // one frame keeps the first save).
                let mut slot = MAX_LOCALS_FRAME;
                let mut k = 0usize;
                while k < MAX_LOCALS_FRAME {
                    let s = &frame[k];
                    if s.used
                        && name.len() == s.name_len as usize
                        && &s.name[..s.name_len as usize] == name
                    {
                        slot = k;
                        break;
                    }
                    if !s.used && slot == MAX_LOCALS_FRAME {
                        slot = k;
                    }
                    k += 1;
                }
                if slot == MAX_LOCALS_FRAME {
                    report(cmd, "too many local variables\n");
                    ret = 1;
                    i += 1;
                    continue;
                }
                if !frame[slot].used {
                    let existing = find_var_idx(name);
                    let mut save = LocalSave {
                        used: true,
                        had: existing.is_some(),
                        name_len: name.len() as u8,
                        name: [0; VAR_NAME_MAX],
                        value_len: 0,
                        value: [0; VAR_VALUE_MAX],
                    };
                    save.name[..name.len()].copy_from_slice(name);
                    if let Some(e) = existing {
                        let v = &vars()[e];
                        save.value_len = v.value_len;
                        save.value = v.value;
                    }
                    frame[slot] = save;
                }
                if !set_var(name, value) {
                    report_arg(cmd, a, "cannot assign variable\n");
                    ret = 1;
                }
                i += 1;
            }
        }
    } else if cmd == b"kill" {
        // Only the job form reaches the builtin (see `run_line`: a plain
        // pid list is an external `kill.elf`).
        ret = run_kill_jobs(&argv[1..]);
    } else if cmd == b"printf" {
        // `printf FORMAT [ARGS...]`: the shared ulib engine (also used by
        // printf.elf and awk). No trailing newline of its own.
        if argc < 2 {
            err_puts("usage: printf FORMAT [ARGS...]\n");
            ret = 2;
        } else {
            let fmt = argv[1].to_bytes();
            let mut args: [&[u8]; MAX_ARGC - 1] = [&b""[..]; MAX_ARGC - 1];
            let mut na = 0usize;
            let mut k = 2usize;
            while k < argc && na < args.len() {
                args[na] = argv[k].to_bytes();
                na += 1;
                k += 1;
            }
            let mut ok = true;
            let r = ulib::printf::format_write(fmt, &args[..na], &mut |chunk| {
                if !write_all(STDOUT_FILENO, chunk) {
                    ok = false;
                }
            });
            match r {
                Ok(()) => {
                    if !ok {
                        ret = 1;
                    }
                }
                Err(ulib::printf::PrintfError::InvalidNumber) => {
                    report(cmd, "invalid number\n");
                    ret = 1;
                }
                Err(_) => {
                    report(cmd, "bad conversion\n");
                    ret = 1;
                }
            }
        }
    } else if cmd == b"trap" {
        // `trap` (list), `trap ['cmd'] SIGNAL...` (arm when the text is
        // non-empty and not `-`; disarm/restore otherwise; `''` also DISARMS
        // here -- a POSIX `trap '' SIG` means ignore, but this shell keeps
        // one table entry per signal and models ignore as disarm-to-default,
        // which for HUP/QUIT/TERM/USR1/ALRM is a visible divergence the
        // README documents).
        if argc == 1 {
            let mut i = 0usize;
            while i < NSIG {
                let t = &traps()[i];
                if t.armed {
                    err_write(b"trap -- '");
                    err_write(&t.cmd[..t.cmd_len as usize]);
                    err_write(b"' ");
                    err_puts(trap_sig_name(i as u64));
                }
                i += 1;
            }
        } else if argc < 3 {
            err_puts("usage: trap ['cmd'] SIGNAL...\n");
            ret = 2;
        } else {
            let text = argv[1].to_bytes();
            let mut s = 2;
            while s < argc {
                let a = argv[s].to_bytes();
                let Some(sig) = trap_sig_number(a) else {
                    report_arg(cmd, a, "bad signal\n");
                    ret = 1;
                    s += 1;
                    continue;
                };
                if text.is_empty() || text == b"-" {
                    // Disarm: clear the entry and restore the disposition.
                    traps()[sig as usize] = NO_TRAP;
                    let _ = sig_default(sig);
                    if matches!(sig, SIGINT | SIGTSTP | SIGTTIN | SIGTTOU) {
                        // Back to the shell's OWN ignoring (a bare `trap -
                        // INT` must not leave Ctrl-C able to kill the
                        // shell), not SIG_DFL.
                        let _ = sig_ignore(sig);
                    }
                } else if text.len() > 256 {
                    report(cmd, "command too long\n");
                    ret = 1;
                } else {
                    let mut t = Trap {
                        armed: true,
                        cmd_len: text.len() as u16,
                        cmd: [0; 256],
                    };
                    t.cmd[..text.len()].copy_from_slice(text);
                    traps()[sig as usize] = t;
                    if sig != 0 {
                        let _ = sigaction(sig, trap_handler);
                    }
                }
                s += 1;
            }
        }
    } else if cmd == b"set" {
        // `set` (list option state), `set -e|-x|-u...` / `set +e...`
        // (multiple letters per argument allowed).
        if argc == 1 {
            Line::new()
                .str("e=")
                .str(if set_e() { "on" } else { "off" })
                .str(", u=")
                .str(if set_u() { "on" } else { "off" })
                .str(", x=")
                .str(if set_x() { "on" } else { "off" })
                .str("\n")
                .flush();
        } else {
            let mut i = 1;
            while i < argc {
                let a = argv[i].to_bytes();
                if a.len() < 2 || !matches!(a[0], b'-' | b'+') {
                    report_arg(cmd, a, "bad option\n");
                    ret = 1;
                    i += 1;
                    continue;
                }
                let on = a[0] == b'-';
                let mut k = 1;
                while k < a.len() {
                    match a[k] {
                        b'e' => set_flag_e(on),
                        b'u' => set_flag_u(on),
                        b'x' => set_flag_x(on),
                        _ => {
                            report_arg(cmd, a, "bad option\n");
                            ret = 1;
                        }
                    }
                    k += 1;
                }
                i += 1;
            }
        }
    } else if cmd == b"shift" {
        // `shift [N]`: drop the first N (default 1) positional parameters of
        // the current frame (function, source or top level). N above `$#`
        // (or no parameters at all) is an error.
        let n = if argc == 1 {
            1
        } else if argc == 2 {
            match parse_u64(argv[1].to_bytes()) {
                Some(v) if v > 0 => v,
                _ => {
                    report(b"shift", "numeric argument required\n");
                    ret = 1;
                    0
                }
            }
        } else {
            report(b"shift", "too many arguments\n");
            ret = 1;
            0
        };
        if ret == 0 {
            let f = cur_pos();
            if n > f.argc as u64 {
                report(b"shift", "too many arguments\n");
                ret = 1;
            } else if n > 0 {
                let shift = (n as usize).min(POS_MAX);
                let mut k = shift;
                while k < POS_MAX {
                    f.lens[k - shift] = f.lens[k];
                    f.vals[k - shift] = f.vals[k];
                    k += 1;
                }
                let mut k = POS_MAX - shift;
                while k < POS_MAX {
                    f.lens[k] = 0;
                    f.vals[k] = [0; POS_ARG_MAX];
                    k += 1;
                }
                let new_n = f.n.saturating_sub(shift as u8);
                f.n = new_n;
                f.argc = f.argc.saturating_sub(n as u8);
            }
        }
    } else if cmd == b"unset" {
        // `unset NAME...`: drop the shell variable and, when exported, its
        // environment entry (an empty `env_set` value deletes it). Unsetting
        // an unset name is a no-op.
        if argc == 1 {
            err_puts("usage: unset NAME...\n");
            ret = 2;
        } else {
            let mut i = 1;
            while i < argc {
                let a = argv[i].to_bytes();
                if !valid_var_name(a) || a.len() > VAR_NAME_MAX {
                    report_arg(cmd, a, "bad variable name\n");
                    ret = 1;
                } else if !unset_var(a) {
                    report_arg(cmd, a, "cannot unset variable\n");
                    ret = 1;
                }
                i += 1;
            }
        }
    } else if cmd == b"exec" {
        if argc < 2 {
            err_puts("usage: exec <cmd> [args...]\n");
            ret = 1;
        } else {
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
            ret = 1;
        }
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
    } else if cmd == b"wait" {
        ret = run_wait(argv);
    } else if cmd == b"source" || cmd == b"." {
        ret = run_source(cmd, argv);
    } else if cmd == b"eval" {
        ret = run_eval(argv);
    } else if cmd == b"history" {
        if argc > 1 {
            report(b"history", "too many arguments\n");
            ret = 1;
        } else {
            let total = hist_total();
            let first = total.saturating_sub(HIST_MAX as u64) + 1;
            let mut n = first;
            let mut line = [0u8; LINE_BUF];
            while n <= total {
                if let Some(len) = hist_get(n, &mut line) {
                    Line::new()
                        .num(n)
                        .str(" ")
                        .bytes(&line[..len])
                        .str("\n")
                        .flush();
                }
                n += 1;
            }
        }
    } else if cmd == b"kana" {
        // Global PS/2 kana IME toggle: `kana [on|off|status]`. Uses fd 0's
        // tty (console or pty slave) for the TIOCG/TIOCSKANA ioctl.
        let mut valid = true;
        let set: Option<bool> = if argc == 1 {
            None
        } else if argc == 2 {
            match argv[1].to_bytes() {
                b"on" => Some(true),
                b"off" => Some(false),
                b"status" => None,
                _ => {
                    report(b"kana", "usage: kana [on|off|status]\n");
                    ret = 1;
                    valid = false;
                    None
                }
            }
        } else {
            report(b"kana", "usage: kana [on|off|status]\n");
            ret = 1;
            valid = false;
            None
        };
        if valid {
            let mut cur = 0u64;
            let ok = match set {
                Some(on) => {
                    let r = tiocskana(STDIN_FILENO, on);
                    cur = on as u64;
                    r == 0
                }
                None => tiocgkana(STDIN_FILENO, &mut cur) == 0,
            };
            if ok {
                puts(if cur == 0 {
                    "kana: off\n"
                } else {
                    "kana: on\n"
                });
            } else {
                report(b"kana", "not a tty\n");
                ret = 1;
            }
        }
    } else if cmd == b"test" || cmd == b"[" {
        ret = run_test(argv, cmd == b"[");
    } else if cmd == b"return" {
        let in_source = source_depth() > 0 && func_depth() == source_top_func_depth();
        if func_depth() == 0 && !in_source {
            report(b"return", "not in a function\n");
            ret = 1;
        } else if argc > 2 {
            report(b"return", "too many arguments\n");
            ret = 1;
        } else {
            let mut code = status();
            let mut ok = true;
            if argc == 2 {
                match parse_u64(argv[1].to_bytes()) {
                    Some(v) => code = v,
                    None => {
                        report(b"return", "numeric argument required\n");
                        ret = 1;
                        ok = false;
                    }
                }
            }
            if ok {
                set_control(CONTROL_RETURN, code);
                ret = 0;
            }
        }
    } else if cmd == b"break" || cmd == b"continue" {
        let is_break = cmd == b"break";
        if argc > 2 {
            report(cmd, "too many arguments\n");
            ret = 1;
        } else {
            let n = if argc == 1 {
                Some(1)
            } else {
                match parse_u64(argv[1].to_bytes()) {
                    Some(v) if v > 0 => Some(v),
                    _ => None,
                }
            };
            match n {
                None => {
                    report(cmd, "numeric argument required\n");
                    ret = 1;
                }
                Some(1) if loop_depth() == 0 => {
                    report(cmd, "not in a loop\n");
                    ret = 1;
                }
                Some(n) => {
                    let depth = loop_depth();
                    if depth == 0 {
                        report(cmd, "not in a loop\n");
                        ret = 1;
                    } else {
                        let levels = if n > depth { depth } else { n };
                        set_control(
                            if is_break {
                                CONTROL_BREAK
                            } else {
                                CONTROL_CONTINUE
                            },
                            levels,
                        );
                        ret = 0;
                    }
                }
            }
        }
    } else if cmd == b"true" {
    } else {
        ret = 1;
    }
    ret
}

fn is_builtin(cmd: &[u8]) -> bool {
    cmd == b"exit"
        || cmd == b"echo"
        || cmd == b"clear"
        || cmd == b"help"
        || cmd == b"pid"
        || cmd == b"cd"
        || cmd == b"pwd"
        || cmd == b"export"
        || cmd == b"unset"
        || cmd == b"shift"
        || cmd == b"read"
        || cmd == b"type"
        || cmd == b"local"
        || cmd == b"trap"
        || cmd == b"set"
        || cmd == b"printf"
        || cmd == b"exec"
        || cmd == b"jobs"
        || cmd == b"fg"
        || cmd == b"bg"
        || cmd == b"wait"
        || cmd == b"source"
        || cmd == b"."
        || cmd == b"eval"
        || cmd == b"history"
        || cmd == b"kana"
        || cmd == b"true"
        || cmd == b"false"
        || cmd == b"break"
        || cmd == b"continue"
        || cmd == b"return"
        || cmd == b"test"
        || cmd == b"["
}

/// Special builtins are never overridden by shell functions.
fn is_special_builtin(cmd: &[u8]) -> bool {
    matches!(cmd, b"exit" | b"exec" | b"return" | b"break" | b"continue")
}

/// Most background jobs.
const MAX_JOBS: usize = 16;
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
        err_write(b"sh: ");
        err_write(&jobs()[idx].name[..name_len]);
        err_write(b": exited with status ");
        err_write_status(status);
        err_write(b"\n");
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

/// `[N] done (status S)` for job `idx` (the same line the prompt reaper
/// prints), used by `wait` before removing the job slot.
fn print_job_done(idx: usize) {
    let number = idx as u64 + 1;
    let status = jobs()[idx].status;
    add_status(
        Line::new().str("[").num(number).str("] done (status "),
        status,
    )
    .str(")\n")
    .flush();
}

fn wait_finish_job(idx: usize) -> u64 {
    let st = jobs()[idx].status;
    print_job_done(idx);
    jobs()[idx] = NO_JOB;
    st
}

fn find_job_pid(pid: u64) -> Option<(usize, usize)> {
    let mut i = 0;
    while i < MAX_JOBS {
        let j = &jobs()[i];
        if j.used {
            let mut k = 0;
            while k < j.n {
                if j.pids[k] == pid {
                    return Some((i, k));
                }
                k += 1;
            }
        }
        i += 1;
    }
    None
}

/// Wait for every remaining stage of job `idx`, then report and clear it.
/// A job that is currently stopped is left alone (the caller handles it).
fn wait_job_all(idx: usize) -> u64 {
    if !jobs()[idx].used {
        return 127;
    }
    if jobs()[idx].stopped && !job_finished(&jobs()[idx]) {
        return 0;
    }
    let n = jobs()[idx].n;
    let mut k = 0;
    while k < n {
        if !jobs()[idx].done[k] {
            let pid = jobs()[idx].pids[k];
            let mut st = 0u64;
            let r = wait_flags(pid, Some(&mut st), 0);
            if r == pid as i64 {
                if wifstopped(st) {
                    job_note_stop(pid);
                } else if !wifcontinued(st) {
                    job_note(pid, st);
                }
            } else {
                jobs()[idx].done[k] = true;
                if k == jobs()[idx].n - 1 {
                    jobs()[idx].status = STATUS_UNKNOWN;
                }
            }
        }
        k += 1;
    }
    if jobs()[idx].used && job_finished(&jobs()[idx]) {
        wait_finish_job(idx)
    } else {
        jobs()[idx].status
    }
}

/// `wait [PID|%N ...]`: no arguments waits for all running background jobs
/// (stopped jobs are left in the table) and returns 0; with arguments each is
/// a pid or job number and the last status is returned. Unknown jobs/pids
/// print `sh: wait: <arg>: no such ...` and return 127; a malformed argument
/// returns 1. A completed job prints the usual `[N] done (status S)` line
/// and is removed from the table.
fn run_wait(argv: &[&CStr]) -> u64 {
    if argv.len() == 1 {
        let mut i = 0;
        while i < MAX_JOBS {
            if jobs()[i].used && !jobs()[i].stopped {
                if job_finished(&jobs()[i]) {
                    let _ = wait_finish_job(i);
                } else {
                    let _ = wait_job_all(i);
                }
            }
            i += 1;
        }
        return 0;
    }
    let mut last = 0u64;
    let mut i = 1usize;
    while i < argv.len() {
        let a = argv[i].to_bytes();
        if a.first() == Some(&b'%') {
            let ok = parse_u64(&a[1..]);
            match ok {
                Some(v) if v >= 1 && (v as usize) <= MAX_JOBS && jobs()[v as usize - 1].used => {
                    let idx = v as usize - 1;
                    if job_finished(&jobs()[idx]) {
                        last = wait_finish_job(idx);
                    } else if jobs()[idx].stopped {
                        last = 0;
                    } else {
                        last = wait_job_all(idx);
                    }
                }
                _ => {
                    report_arg(b"wait", a, "no such job\n");
                    return 127;
                }
            }
        } else {
            let Some(pid) = parse_u64(a) else {
                report_arg(b"wait", a, "numeric argument required\n");
                return 1;
            };
            let Some((ji, ki)) = find_job_pid(pid) else {
                report_arg(b"wait", a, "no such child\n");
                return 127;
            };
            if jobs()[ji].done[ki] {
                if job_finished(&jobs()[ji]) {
                    last = wait_finish_job(ji);
                } else {
                    last = 0;
                }
            } else if jobs()[ji].stopped && !job_finished(&jobs()[ji]) {
                last = 0;
            } else {
                let mut st = 0u64;
                let r = wait_flags(pid, Some(&mut st), 0);
                if r == pid as i64 {
                    if wifstopped(st) {
                        job_note_stop(pid);
                        last = 0;
                    } else if wifcontinued(st) {
                        last = 0;
                    } else {
                        job_note(pid, st);
                        if job_finished(&jobs()[ji]) {
                            last = wait_finish_job(ji);
                        } else {
                            last = st;
                        }
                    }
                } else {
                    jobs()[ji].done[ki] = true;
                    if ki == jobs()[ji].n - 1 {
                        jobs()[ji].status = STATUS_UNKNOWN;
                    }
                    if job_finished(&jobs()[ji]) {
                        last = wait_finish_job(ji);
                    } else {
                        last = 1;
                    }
                }
            }
        }
        i += 1;
    }
    last
}

/// Exit the shell: print and SIGKILL every stopped job (the kernel also kills
/// a stopped group orphaned by the exit; this makes it visible), leave running
/// background jobs alone, then exit.
fn sh_quit(code: u64) -> ! {
    if pipeline_child() {
        exit(code)
    }
    // `trap 'cmd' EXIT` runs before the teardown (its own `exit` would
    // recurse; a guard flag makes the second call a plain exit).
    if traps()[0].armed && !exit_trap_running() {
        set_exit_trap_running(true);
        run_trap_cmd(&traps()[0]);
        set_exit_trap_running(false);
    }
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
    stop_auto_supervisor();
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

/// Run one parsed pipeline and return its status (the last stage).
fn run_line(
    buf: &[u8; TOK_BUF],
    starts: &[usize; MAX_TOK],
    ends: &[usize; MAX_TOK],
    p: &Pipeline,
    background: bool,
) -> u64 {
    // argv of every stage as C strings.
    let mut argv = [[c""; MAX_ARGC]; MAX_STAGES];
    let mut s = 0;
    while s < p.stages {
        if p.len[s] > MAX_ARGC {
            err_puts("sh: too many arguments (max 16)\n");
            return 1;
        }
        let mut k = 0;
        while k < p.len[s] {
            let t = p.words[p.first[s] + k];
            // SAFETY: tokenization wrote a NUL at `ends[t]`.
            argv[s][k] = unsafe { CStr::from_bytes_with_nul_unchecked(&buf[starts[t]..=ends[t]]) };
            k += 1;
        }
        if argv[s][0].to_bytes().is_empty() {
            err_puts("sh: empty command\n");
            return 1;
        }
        s += 1;
    }

    // Resolve each stage: a shell function (unless it is a special builtin)
    // takes precedence over regular builtins; everything else is external.
    let mut shell_stage = [false; MAX_STAGES];
    let mut func_idx = [None; MAX_STAGES];
    s = 0;
    while s < p.stages {
        let c = argv[s][0].to_bytes();
        let fi = if is_special_builtin(c) {
            None
        } else {
            find_func(c)
        };
        if fi.is_some() {
            shell_stage[s] = true;
            func_idx[s] = fi;
        } else if is_builtin(c) {
            // `kana` is interactive-tty-only and keeps its historical
            // pipeline rejection; other builtins run in a forked child.
            if p.stages > 1 && c == b"kana" {
                report(c, "builtin cannot be used in a pipeline\n");
                return 1;
            }
            shell_stage[s] = true;
        } else if c == b"kill" && argv[s].len() > 1 {
            // `kill` is a builtin ONLY for the job form (`%N`/`%%`
            // targets): a plain pid list stays an external `kill.elf` so
            // its exit-status reporting (`sh: kill: exited with status N`)
            // and error text stay byte-identical.
            let args = &argv[s][1..];
            let targets_are_jobs = {
                let mut a = 0usize;
                let a0 = args[0].to_bytes();
                if a0.len() >= 2 && a0[0] == b'-' {
                    a = 1;
                }
                a < args.len()
                    && args[a..].iter().all(|x| {
                        let b = x.to_bytes();
                        b == b"%%"
                            || (b.len() >= 2
                                && b[0] == b'%'
                                && b[1..].iter().all(|c| c.is_ascii_digit()))
                    })
            };
            if targets_are_jobs {
                shell_stage[s] = true;
            }
        }
        s += 1;
    }
    let shell_cmd = p.stages == 1 && shell_stage[0];
    // A background pipeline needs a free job slot before anything starts.
    if background && !shell_cmd && jobs().iter().all(|j| j.used) {
        err_puts("sh: too many jobs\n");
        return 1;
    }
    let Some(mut red) = open_redirs(buf, starts, ends, p) else {
        return 1;
    };
    if shell_cmd {
        // Single-stage builtin/function: apply fd 0/1/2 redirections around
        // the call and restore them afterwards (`exec`/`exit` win or leave
        // the saved descriptors CLOEXEC).
        let fi = func_idx[0];
        let (mut saved_in, mut saved_out, mut saved_err) = (-1i64, -1i64, -1i64);
        if p.nred > 0 {
            saved_in = save_fd(STDIN_FILENO);
            saved_out = save_fd(STDOUT_FILENO);
            saved_err = save_fd(STDERR_FILENO);
            apply_stage_redirs(p, &red, 0, -1, -1);
        }
        close_redirs(&mut red);
        let st = if let Some(fi) = fi {
            run_function(fi, &argv[0][..p.len[0]])
        } else {
            run_builtin(&argv[0][..p.len[0]])
        };
        restore_redir(saved_err, STDERR_FILENO);
        restore_redir(saved_out, STDOUT_FILENO);
        restore_redir(saved_in, STDIN_FILENO);
        return st;
    }

    // Pipeline. `saved_in`/`saved_out`/`saved_err` are the shell's own 0/1/2.
    let saved_in = save_fd(STDIN_FILENO);
    let saved_out = save_fd(STDOUT_FILENO);
    let saved_err = save_fd(STDERR_FILENO);
    let mut pids = [0u64; MAX_STAGES];
    let mut spawned = 0;
    let mut prev_rd: i64 = -1;
    let mut failed = false;
    s = 0;
    while s < p.stages {
        let (mut rd_next, mut wr) = (-1i64, -1i64);
        if s + 1 < p.stages {
            let Some((r, w)) = pipe_flags(O_CLOEXEC) else {
                err_puts("sh: cannot create a pipe\n");
                failed = true;
                break;
            };
            rd_next = r as i64;
            wr = w as i64;
        }
        let in_src = if s == 0 { -1 } else { prev_rd };
        let out_src = if s + 1 < p.stages { wr } else { -1 };

        if shell_stage[s] {
            // Forked child running a builtin/function. A sync pipe keeps the
            // child idle until the parent has created its process group and
            // (for a foreground stage 0) made it the tty foreground group;
            // the parent does the fd redirection after the fork so its own
            // fd 0 stays on the tty for tcsetpgrp.
            let Some((sync_r, sync_w)) = pipe_flags(O_CLOEXEC) else {
                err_puts("sh: cannot create a pipe\n");
                close_opt(wr);
                close_opt(rd_next);
                failed = true;
                break;
            };
            let child = fork();
            if child == 0 {
                close(sync_w);
                let mut go = [0u8; 1];
                let n = read(sync_r, &mut go);
                close(sync_r);
                if n != 1 {
                    exit(1)
                }
                apply_stage_redirs(p, &red, s, in_src, out_src);
                let mut fd = 3u64;
                while fd < MAX_FDS as u64 {
                    let _ = close(fd);
                    fd += 1;
                }
                let _ = sig_default(SIGINT);
                let _ = sig_default(SIGTSTP);
                let _ = sig_default(SIGTTIN);
                let _ = sig_default(SIGTTOU);
                set_pipeline_child();
                let st = if let Some(fi) = func_idx[s] {
                    run_function(fi, &argv[s][..p.len[s]])
                } else {
                    run_builtin(&argv[s][..p.len[s]])
                };
                exit(st)
            }
            close(sync_r);
            if child < 0 {
                close(sync_w);
                close_opt(wr);
                close_opt(prev_rd);
                close_opt(rd_next);
                prev_rd = -1;
                report(argv[s][0].to_bytes(), "cannot fork\n");
                failed = true;
                break;
            }
            let cpid = child as u64;
            if s == 0 {
                let _ = setpgid(cpid, cpid);
                if !background {
                    let _ = tcsetpgrp(STDIN_FILENO, cpid);
                }
            } else {
                let _ = setpgid(cpid, pids[0]);
            }
            let _ = write_all(sync_w, &[1u8]);
            close(sync_w);
            // Parent drops its pipe copies: the child holds its ends on
            // fds 0/1/2 (and closes everything >= 3 before running).
            close_opt(wr);
            close_opt(prev_rd);
            prev_rd = rd_next;
            pids[spawned] = cpid;
            spawned += 1;
            s += 1;
            continue;
        }

        // External stage: redirect the shell's 0/1/2 around `spawn`.
        apply_stage_redirs(p, &red, s, in_src, out_src);
        // Stage 0 starts the job's process group (and makes it foreground
        // atomically for a foreground line); later stages join that group.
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
        if saved_in >= 0 {
            dup2(saved_in as u64, STDIN_FILENO);
        }
        if saved_out >= 0 {
            dup2(saved_out as u64, STDOUT_FILENO);
        }
        if saved_err >= 0 {
            dup2(saved_err as u64, STDERR_FILENO);
        }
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
    close_redirs(&mut red);
    close_opt(saved_in);
    close_opt(saved_out);
    close_opt(saved_err);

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
        return 1;
    }
    if background {
        // Its own group, not waited for; the prompt reaper reports events.
        if let Some(i) = add_job(&pids[..spawned], pids[0], argv[0][0].to_bytes()) {
            set_last_bg_pid(pids[spawned - 1]);
            Line::new()
                .str("[")
                .num(i as u64 + 1)
                .str("] ")
                .num(pids[spawned - 1])
                .str("\n")
                .flush();
            return 0;
        }
        return 1;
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
            return 0;
        } else {
            // No table slot: never leave a stopped job unreachable. Kill the
            // group and reap it; A1 terminates the stopped stages themselves.
            err_puts("sh: too many jobs, killing stopped job\n");
            kill_group(pids[0], SIGKILL);
            wait_line(&pids[..spawned], spawned, &mut done, &mut status);
            return 1;
        }
    }
    // Only a finished job gives the shell its cooked default back; a stopped
    // job keeps the mode it set for the next fg.
    restore_tty();
    if status != 0 {
        let w = argv[p.stages - 1][0].to_bytes();
        err_write(b"sh: ");
        err_write(w);
        err_write(b": exited with status ");
        err_write_status(status);
        err_write(b"\n");
    }
    status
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
        err_write(b"sh: ");
        err_write(self.path.to_bytes());
        err_write(b": line too long\n");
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

/// Effective length of `line` after removing an unquoted `#` comment that
/// starts a word (start of line, after whitespace, or after an operator).
fn comment_len(line: &[u8]) -> usize {
    let mut i = 0usize;
    let mut single = false;
    let mut double = false;
    let mut in_word = false;
    while i < line.len() {
        let b = line[i];
        if single {
            if b == b'\'' {
                single = false;
            }
            i += 1;
            continue;
        }
        if double {
            if b == b'\\' && i + 1 < line.len() {
                i += 2;
                continue;
            }
            if b == b'$' && i + 1 < line.len() && line[i + 1] == b'(' {
                if i + 2 < line.len() && line[i + 2] == b'(' {
                    i = arith_end(line, i).unwrap_or(line.len());
                } else {
                    i = subst_end(line, i).unwrap_or(line.len());
                }
                continue;
            }
            if b == b'"' {
                double = false;
            }
            i += 1;
            continue;
        }
        if b == b'$' && i + 1 < line.len() && line[i + 1] == b'(' {
            if i + 2 < line.len() && line[i + 2] == b'(' {
                i = arith_end(line, i).unwrap_or(line.len());
            } else {
                i = subst_end(line, i).unwrap_or(line.len());
            }
            in_word = true;
            continue;
        }
        match b {
            b'\'' => {
                single = true;
                in_word = true;
                i += 1;
            }
            b'"' => {
                double = true;
                in_word = true;
                i += 1;
            }
            b'\\' => {
                in_word = true;
                i += if i + 1 < line.len() { 2 } else { 1 };
            }
            b'#' if !in_word => return i,
            b' ' | b'\t' => {
                in_word = false;
                i += 1;
            }
            b';' | b'&' | b'|' | b'<' | b'>' => {
                in_word = false;
                i += 1;
            }
            _ => {
                in_word = true;
                i += 1;
            }
        }
    }
    line.len()
}

/// Raw token kinds for the compound-command parser.
const RT_WORD: u8 = 0;
const RT_SEP: u8 = 1;
const RT_AND: u8 = 2;
const RT_OR: u8 = 3;
const RT_BG: u8 = 4;
const RT_PIPE: u8 = 5;
const RT_REDIR: u8 = 6;
const RT_LPAREN: u8 = 7;
const RT_RPAREN: u8 = 8;
const RT_DSEMI: u8 = 9;
/// The `<<` here-document operator (the token span covers only the `<<`
/// bytes; the tag word follows as an RT_WORD and the body is skipped).
const RT_HEREDOC: u8 = 10;
/// Here-documents per simple command.
const MAX_HDOCS: usize = 4;
/// Expanded heredoc budget (matches WORD_BUF).
const HDOC_MAX: usize = 2048;

/// One here-document of a simple command: the body's byte range on the FULL
/// compound source and whether the tag was quoted (a quoted tag suppresses
/// expansion in the body).
#[derive(Clone, Copy)]
struct HdocRef {
    quoted: bool,
    body_start: usize,
    body_end: usize,
}

const NO_HDOC: HdocRef = HdocRef {
    quoted: false,
    body_start: 0,
    body_end: 0,
};

#[derive(Clone, Copy)]
struct RawTok {
    start: u16,
    end: u16,
    kind: u8,
}

const NO_RTOK: RawTok = RawTok {
    start: 0,
    end: 0,
    kind: RT_WORD,
};

#[derive(Clone, Copy, PartialEq)]
enum Kw {
    If,
    Then,
    Elif,
    Else,
    Fi,
    For,
    Do,
    Done,
    While,
    Until,
    Case,
    Esac,
    Dsemi,
}

/// Raw lexer for compound commands. It keeps quote/backslash bytes in the
/// span (the simple-command tokenizer expands them later) and turns newlines
/// into separators. Never expands variables or globs.
fn raw_tokenize(src: &[u8], out: &mut [RawTok; MAX_RTOK]) -> Result<usize, &'static str> {
    let mut n = 0usize;
    let mut i = 0usize;
    while i < src.len() {
        let b = src[i];
        if b == b' ' || b == b'\t' {
            i += 1;
            continue;
        }
        let (kind, len) = match b {
            b'\n' => (RT_SEP, 1usize),
            b';' => {
                if i + 1 < src.len() && src[i + 1] == b';' {
                    (RT_DSEMI, 2usize)
                } else {
                    (RT_SEP, 1usize)
                }
            }
            b'(' => (RT_LPAREN, 1),
            b')' => (RT_RPAREN, 1),
            b'&' => {
                if i + 1 < src.len() && src[i + 1] == b'&' {
                    (RT_AND, 2)
                } else {
                    (RT_BG, 1)
                }
            }
            b'|' => {
                if i + 1 < src.len() && src[i + 1] == b'|' {
                    (RT_OR, 2)
                } else {
                    (RT_PIPE, 1)
                }
            }
            b'<' => {
                if i + 1 < src.len() && src[i + 1] == b'<' {
                    // Here-document: `<<TAG ... body ... TAG`. The body bytes
                    // stay in `src` for the executor; the token stream skips
                    // them (an unterminated body leaves the tokens ending
                    // here so `scan_depth` reports the construct open).
                    let Some((tstart, tend)) = heredoc_tag_span(src, i) else {
                        return Err("syntax error\n");
                    };
                    if n + 2 > MAX_RTOK {
                        return Err("too many tokens\n");
                    }
                    let tag = &src[tstart..tend];
                    let body_after = match heredoc_body_end(src, tend, tag) {
                        Some(after) => after,
                        None => tend, // unterminated: stop the token stream
                    };
                    out[n] = RawTok {
                        start: i as u16,
                        end: (i + 2) as u16,
                        kind: RT_HEREDOC,
                    };
                    n += 1;
                    // Tokenize the tag word (so the parser can read it).
                    out[n] = RawTok {
                        start: tstart as u16,
                        end: tend as u16,
                        kind: RT_WORD,
                    };
                    n += 1;
                    i = body_after;
                    continue;
                }
                (RT_REDIR, 1)
            }
            _ => {
                let start = i;
                let mut single = false;
                let mut double = false;
                while i < src.len() {
                    let c = src[i];
                    if single {
                        if c == b'\'' {
                            single = false;
                        }
                        i += 1;
                        continue;
                    }
                    if double {
                        if c == b'\\' && i + 1 < src.len() {
                            i += 2;
                            continue;
                        }
                        if c == b'$' && i + 1 < src.len() && src[i + 1] == b'(' {
                            if i + 2 < src.len() && src[i + 2] == b'(' {
                                i = arith_end(src, i)?;
                            } else {
                                i = subst_end(src, i)?;
                            }
                            continue;
                        }
                        if c == b'"' {
                            double = false;
                        }
                        i += 1;
                        continue;
                    }
                    if c == b'\'' {
                        single = true;
                        i += 1;
                        continue;
                    }
                    if c == b'"' {
                        double = true;
                        i += 1;
                        continue;
                    }
                    if c == b'\\' && i + 1 < src.len() {
                        i += 2;
                        continue;
                    }
                    if c == b'$' && i + 1 < src.len() && src[i + 1] == b'(' {
                        if i + 2 < src.len() && src[i + 2] == b'(' {
                            i = arith_end(src, i)?;
                        } else {
                            i = subst_end(src, i)?;
                        }
                        continue;
                    }
                    if c == b'(' && i + 1 < src.len() && src[i + 1] == b')' && i > start {
                        i += 2;
                        continue;
                    }
                    if c == b'{' && i > start && src[i - 1] == b')' {
                        break;
                    }
                    if c == b')'
                        || c == b' '
                        || c == b'\t'
                        || c == b'\n'
                        || c == b';'
                        || c == b'&'
                        || c == b'|'
                        || c == b'<'
                        || c == b'>'
                    {
                        break;
                    }
                    i += 1;
                }
                if i == start {
                    i += 1;
                    (RT_WORD, 1)
                } else {
                    (RT_WORD, i - start)
                }
            }
        };
        if kind == RT_WORD {
            if n == MAX_RTOK {
                return Err("too many tokens\n");
            }
            out[n] = RawTok {
                start: i.saturating_sub(len) as u16,
                end: i as u16,
                kind,
            };
            n += 1;
        } else {
            if n == MAX_RTOK {
                return Err("too many tokens\n");
            }
            out[n] = RawTok {
                start: i as u16,
                end: (i + len) as u16,
                kind,
            };
            n += 1;
            i += len;
        }
    }
    Ok(n)
}

/// Scan one here-document body starting at `after_tag` (just past the tag
/// word and its trailing newline region): the body runs until a physical
/// line that is exactly `tag` (the tag word with its original quotes, since
/// the raw lexer keeps them in the span). Returns the index of the line
/// AFTER the terminator (the tokenizer resumes there), or `None` when no
/// terminator appears (the caller treats the construct as unterminated and
/// reads more physical lines).
fn heredoc_body_end(src: &[u8], after_tag: usize, tag: &[u8]) -> Option<usize> {
    let mut i = after_tag;
    // Skip to the end of the current physical line (the tag's line).
    while i < src.len() && src[i] != b'\n' {
        i += 1;
    }
    if i < src.len() {
        i += 1; // past the newline
    }
    // One physical line at a time; a line equal to the tag ends the body.
    while i <= src.len() {
        let start = i;
        let mut end = i;
        while end < src.len() && src[end] != b'\n' {
            end += 1;
        }
        let line = &src[start..end];
        if line == tag {
            return Some(end + 1);
        }
        if end >= src.len() {
            return None; // no terminator
        }
        i = end + 1;
    }
    None
}

/// The `<<` operator's tag word after `i` (already at the `<<`): advances
/// past the tag and returns the tag span, or `None` for a missing tag
/// (a syntax error).
fn heredoc_tag_span(src: &[u8], i: usize) -> Option<(usize, usize)> {
    let mut j = i + 2;
    while j < src.len() && matches!(src[j], b' ' | b'\t') {
        j += 1;
    }
    if j >= src.len() {
        return None;
    }
    let start = j;
    // The tag is one word: up to a blank, newline or operator byte.
    while j < src.len()
        && !matches!(
            src[j],
            b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'<' | b'>'
        )
    {
        j += 1;
    }
    if j == start {
        return None;
    }
    Some((start, j))
}

fn kw_at(src: &[u8], tok: RawTok) -> Option<Kw> {
    if tok.kind != RT_WORD {
        return None;
    }
    let w = &src[tok.start as usize..tok.end as usize];
    match w {
        b"if" => Some(Kw::If),
        b"then" => Some(Kw::Then),
        b"elif" => Some(Kw::Elif),
        b"else" => Some(Kw::Else),
        b"fi" => Some(Kw::Fi),
        b"for" => Some(Kw::For),
        b"do" => Some(Kw::Do),
        b"done" => Some(Kw::Done),
        b"while" => Some(Kw::While),
        b"until" => Some(Kw::Until),
        b"case" => Some(Kw::Case),
        b"esac" => Some(Kw::Esac),
        _ => None,
    }
}

fn word_is(src: &[u8], tok: RawTok, want: &[u8]) -> bool {
    tok.kind == RT_WORD && &src[tok.start as usize..tok.end as usize] == want
}

fn is_list_op(kind: u8) -> bool {
    matches!(kind, RT_SEP | RT_AND | RT_OR | RT_BG | RT_DSEMI)
}

fn func_header_bool(w: &[u8]) -> bool {
    w.len() >= 2 && &w[w.len() - 2..] == b"()"
}

fn func_header_name(w: &[u8]) -> Result<Option<&[u8]>, &'static str> {
    if !func_header_bool(w) {
        return Ok(None);
    }
    let name = &w[..w.len() - 2];
    if name.is_empty() {
        return Err("syntax error\n");
    }
    if name.len() > FUNC_NAME_MAX {
        return Err("function name too long\n");
    }
    if !valid_var_name(name) {
        return Err("bad function name\n");
    }
    Ok(Some(name))
}

fn find_func(name: &[u8]) -> Option<usize> {
    let fs = funcs();
    let mut i = 0usize;
    while i < MAX_FUNCS {
        if fs[i].used && &fs[i].name[..fs[i].name_len as usize] == name {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn set_func(name: &[u8], body: &[u8]) -> Result<(), &'static str> {
    if body.len() > FUNC_BODY_MAX {
        return Err("function body too long\n");
    }
    let fs = funcs();
    let mut idx = MAX_FUNCS;
    let mut i = 0usize;
    while i < MAX_FUNCS {
        if fs[i].used && &fs[i].name[..fs[i].name_len as usize] == name {
            idx = i;
            break;
        }
        if !fs[i].used && idx == MAX_FUNCS {
            idx = i;
        }
        i += 1;
    }
    if idx == MAX_FUNCS {
        return Err("too many functions\n");
    }
    let f = &mut fs[idx];
    *f = NO_FUNC;
    f.used = true;
    f.name_len = name.len() as u8;
    f.name[..name.len()].copy_from_slice(name);
    f.body_len = body.len() as u16;
    f.body[..body.len()].copy_from_slice(body);
    Ok(())
}

/// Find the matching bare `}` closing a function body opened at `open`.
fn find_func_close(
    src: &[u8],
    toks: &[RawTok],
    open: usize,
    end: usize,
) -> Result<usize, &'static str> {
    let mut depth = 1usize;
    let mut cmd_pos = true;
    let mut expect_brace = false;
    let mut i = open + 1;
    while i < end {
        let tok = toks[i];
        if expect_brace {
            if tok.kind == RT_WORD && word_is(src, tok, b"{") {
                depth += 1;
                expect_brace = false;
                cmd_pos = true;
                i += 1;
                continue;
            }
            return Err("syntax error\n");
        }
        match tok.kind {
            RT_SEP | RT_AND | RT_OR | RT_BG | RT_PIPE | RT_DSEMI => cmd_pos = true,
            RT_RPAREN => cmd_pos = true,
            RT_REDIR | RT_LPAREN => {}
            RT_WORD if cmd_pos => {
                let w = &src[tok.start as usize..tok.end as usize];
                if w == b"}" {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(i);
                    }
                    cmd_pos = false;
                } else if w == b"{" {
                    return Err("syntax error\n");
                } else if let Some(k) = kw_at(src, tok) {
                    match k {
                        Kw::Then | Kw::Elif | Kw::Else | Kw::Do | Kw::Case => cmd_pos = true,
                        _ => cmd_pos = false,
                    }
                } else if func_header_bool(w) {
                    expect_brace = true;
                    cmd_pos = false;
                } else {
                    cmd_pos = false;
                }
            }
            _ => {}
        }
        i += 1;
    }
    Err("syntax error\n")
}

/// Run a stored function in the current shell with a fresh positional frame.
fn run_function(idx: usize, argv: &[&CStr]) -> u64 {
    let depth = func_depth();
    if depth >= MAX_FUNC_DEPTH {
        err_puts("sh: too deeply nested\n");
        return 1;
    }
    let (fname, flen, body, blen) = {
        let fs = funcs();
        if idx >= MAX_FUNCS || !fs[idx].used {
            return 1;
        }
        let flen = fs[idx].name_len as usize;
        let mut fname = [0u8; FUNC_NAME_MAX];
        fname[..flen].copy_from_slice(&fs[idx].name[..flen]);
        let blen = fs[idx].body_len as usize;
        let mut body = [0u8; FUNC_BODY_MAX];
        body[..blen].copy_from_slice(&fs[idx].body[..blen]);
        (fname, flen, body, blen)
    };
    let nargs = argv.len().saturating_sub(1);
    let mut frame = NO_POS;
    frame.argc = nargs.min(255) as u8;
    frame.n = nargs.min(POS_MAX) as u8;
    frame.name_len = flen as u8;
    frame.name[..flen].copy_from_slice(&fname[..flen]);
    let mut k = 0usize;
    while k < frame.n as usize {
        let b = argv[k + 1].to_bytes();
        if b.len() > POS_ARG_MAX {
            err_puts("sh: function argument too long\n");
            return 1;
        }
        frame.lens[k] = b.len() as u16;
        frame.vals[k][..b.len()].copy_from_slice(b);
        k += 1;
    }
    pos_stack()[depth as usize] = frame;
    set_func_depth(depth + 1);
    locals_clear(depth + 1);
    let mut rtoks = [NO_RTOK; MAX_RTOK];
    let res = match raw_tokenize(&body[..blen], &mut rtoks) {
        Ok(ntoks) => run_list(&body[..blen], &rtoks[..ntoks], 0, ntoks, &[], 0, true),
        Err(msg) => Err(msg),
    };
    set_func_depth(depth);
    // Restore the caller's variables saved by `local` on EVERY exit path
    // (return, break/continue propagation, syntax error, plain completion).
    locals_restore(depth + 1);
    match res {
        Err(msg) => {
            clear_control();
            err_write(b"sh: ");
            err_puts(msg);
            1
        }
        Ok(r) => {
            if r.stop.is_some() {
                clear_control();
                err_puts("sh: syntax error\n");
                1
            } else if r.control {
                let kind = control_kind();
                let val = control_levels();
                if kind == CONTROL_RETURN {
                    clear_control();
                    set_status(val);
                    val
                } else {
                    // break/continue propagate to the caller's loop.
                    set_status(r.st);
                    r.st
                }
            } else {
                set_status(r.st);
                r.st
            }
        }
    }
}

fn run_func_def(
    src: &[u8],
    toks: &[RawTok],
    header_i: usize,
    end: usize,
    nest: u8,
    exec: bool,
) -> Result<BranchRes, &'static str> {
    let htok = toks[header_i];
    let hw = &src[htok.start as usize..htok.end as usize];
    let Some(name) = func_header_name(hw)? else {
        return Err("syntax error\n");
    };
    if header_i + 1 >= end || !word_is(src, toks[header_i + 1], b"{") {
        return Err("syntax error\n");
    }
    let open = header_i + 1;
    let close = find_func_close(src, toks, open, end)?;
    let body_start = open + 1;
    let _ = run_list(src, toks, body_start, close, &[], nest, false)?;
    let body: &[u8] = if body_start < close {
        &src[toks[body_start].start as usize..toks[close - 1].end as usize]
    } else {
        &[]
    };
    if body.len() > FUNC_BODY_MAX {
        return Err("function body too long\n");
    }
    if exec {
        set_func(name, body)?;
    }
    Ok(BranchRes {
        next: close + 1,
        st: 0,
        control: false,
    })
}

/// Scan raw tokens for the compound nesting depth and whether any structural
/// keyword/function-definition appears at command position. Incomplete blocks
/// have depth > 0; function-body braces count toward the depth.
fn scan_depth(src: &[u8], toks: &[RawTok]) -> (i32, bool) {
    let mut kw_depth = 0i32;
    let mut brace_depth = 0i32;
    let mut paren_depth = 0i32;
    let mut heredoc_depth = 0i32;
    let mut expect_brace = false;
    let mut saw = false;
    let mut cmd_pos = true;
    let mut i = 0usize;
    while i < toks.len() {
        let tok = toks[i];
        if expect_brace {
            if tok.kind == RT_WORD && word_is(src, tok, b"{") {
                brace_depth += 1;
                saw = true;
                expect_brace = false;
                cmd_pos = true;
                continue;
            }
            expect_brace = false;
            saw = true;
            cmd_pos = true;
        }
        if tok.kind == RT_HEREDOC {
            // A here-document: `heredoc_body_end` found the body when the
            // token stream continues past the tag; an unterminated body
            // stops the tokens right after the tag word, which is exactly
            // what this scan sees (and counts as an open construct).
            saw = true;
            let tag_tok = toks.get(i + 1).copied();
            let open = match tag_tok {
                Some(t) if t.kind == RT_WORD => {
                    let tag = &src[t.start as usize..t.end as usize];
                    heredoc_body_end(src, t.end as usize, tag).is_none()
                }
                _ => true,
            };
            if open {
                heredoc_depth += 1;
            }
            cmd_pos = false;
            i += 1;
            if toks.get(i).is_some_and(|t| t.kind == RT_WORD) {
                i += 1; // the tag word
            }
            continue;
        }
        match tok.kind {
            RT_SEP | RT_AND | RT_OR | RT_BG | RT_PIPE | RT_DSEMI => cmd_pos = true,
            RT_RPAREN => {
                // A closing subshell `)`; `case` clauses close on their own
                // `)` (also RT_RPAREN), but `run_case` never passes them to
                // scan_depth through this path (the case word/patterns are
                // scanned with cmd_pos logic below).
                if paren_depth > 0 {
                    paren_depth -= 1;
                }
                cmd_pos = true;
            }
            RT_LPAREN if cmd_pos => {
                // A subshell at command position opens a paren group. (A
                // `case` pattern's leading `(` is NOT at command position:
                // the `case` word set cmd_pos = false.)
                paren_depth += 1;
                saw = true;
                cmd_pos = true;
            }
            RT_REDIR | RT_LPAREN => {}
            RT_WORD if cmd_pos => match kw_at(src, tok) {
                Some(Kw::If | Kw::For | Kw::While | Kw::Until | Kw::Case) => {
                    kw_depth += 1;
                    saw = true;
                    cmd_pos = true;
                }
                Some(Kw::Then | Kw::Elif | Kw::Else | Kw::Do) => {
                    saw = true;
                    cmd_pos = true;
                }
                Some(Kw::Fi | Kw::Done | Kw::Esac) => {
                    saw = true;
                    kw_depth -= 1;
                    cmd_pos = false;
                }
                Some(Kw::Dsemi) => {
                    cmd_pos = true;
                }
                None => {
                    let w = &src[tok.start as usize..tok.end as usize];
                    if w == b"}" {
                        saw = true;
                        if brace_depth > 0 {
                            brace_depth -= 1;
                        }
                        cmd_pos = false;
                    } else if w == b"{" {
                        saw = true;
                        cmd_pos = false;
                    } else if func_header_bool(w) {
                        saw = true;
                        expect_brace = true;
                        cmd_pos = false;
                    } else if w == b"!" {
                        // `!` at command position is the pipeline-negation
                        // reserved word: force the compound path so
                        // `run_list` handles it (the negated command itself
                        // may be a simple pipeline).
                        saw = true;
                        cmd_pos = true;
                    } else {
                        cmd_pos = false;
                    }
                }
            },
            _ => {}
        }
        i += 1;
    }
    (kw_depth + brace_depth + paren_depth + heredoc_depth, saw)
}

fn has_tokens(toks: &[RawTok], start: usize, end: usize) -> bool {
    let mut i = start;
    while i < end {
        if toks[i].kind != RT_SEP {
            return true;
        }
        i += 1;
    }
    false
}
/// Find the `)` closing a subshell opened at `toks[open]` (`RT_LPAREN`).
/// Nested `( ... )` groups and `case` clause `)`/`;;` bodies are handled by
/// tracking the construct kind: a `case` keyword enters case mode where the
/// pattern `)` and the `;;` belong to the clause, not to this group.
fn find_subshell_close(
    src: &[u8],
    toks: &[RawTok],
    open: usize,
    end: usize,
) -> Result<usize, &'static str> {
    let mut depth = 1usize;
    let mut i = open + 1;
    // Inside a `case` clause pattern: the next `)` closes the PATTERN.
    let mut in_case = 0usize;
    while i < end {
        match toks[i].kind {
            RT_LPAREN => {
                // A `(` at this position is a pattern-grouping or a nested
                // subshell; a nested subshell only counts when the previous
                // token is a separator/list operator (command position).
                let prev_cmd_pos = i == 0
                    || matches!(
                        toks[i - 1].kind,
                        RT_SEP | RT_AND | RT_OR | RT_BG | RT_DSEMI | RT_LPAREN
                    )
                    || toks[i - 1].kind == RT_RPAREN;
                if in_case == 0 && prev_cmd_pos {
                    depth += 1;
                }
            }
            RT_RPAREN => {
                if in_case > 0 {
                    // Case-clause pattern close (or the one after `in`).
                    // Both belong to the clause; the clause body follows and
                    // runs until `;;`/`esac`.
                    i += 1;
                    continue;
                }
                depth -= 1;
                if depth == 0 {
                    return Ok(i);
                }
            }
            RT_WORD => {
                // `case` starts clause scanning; `esac` ends it. This only
                // approximates command position, which is enough because a
                // `case` inside a subshell body always sits at command
                // position relative to this scan (the body starts fresh).
                let w = &src[toks[i].start as usize..toks[i].end as usize];
                if w == b"case" && in_case == 0 {
                    in_case += 1;
                } else if w == b"esac" && in_case > 0 {
                    in_case -= 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    Err("syntax error\n")
}

/// Run a subshell body in a forked child and return its status. The child
/// keeps the parent's fds, variables, functions and positional frames
/// (CoW), runs the list, and exits with its status; a stop inside the child
/// is not a job (the kernel's orphan rules apply, documented divergence).
fn run_subshell(src: &[u8], toks: &[RawTok], body_start: usize, close: usize) -> u64 {
    let child = fork();
    if child < 0 {
        err_puts("sh: cannot fork\n");
        return 1;
    }
    if child == 0 {
        set_pipeline_child();
        set_loop_depth(0);
        clear_control();
        let res = run_list(src, toks, body_start, close, &[], 0, true);
        let st = match res {
            Ok(r) => {
                if r.control {
                    if control_kind() == CONTROL_RETURN {
                        control_levels()
                    } else {
                        r.st
                    }
                } else {
                    r.st
                }
            }
            Err(msg) => {
                err_write(b"sh: ");
                err_puts(msg);
                1
            }
        };
        clear_control();
        exit(st)
    }
    let mut st = 0u64;
    let r = wait_flags(child as u64, Some(&mut st), WUNTRACED);
    if r < 0 {
        return 1;
    }
    if wifstopped(st) {
        // The subshell child stopped (Ctrl-Z inside it): not a job. SIGKILL
        // and reap so no slot or tty ownership leaks.
        let _ = kill(child as u64, SIGKILL);
        let _ = wait_flags(child as u64, Some(&mut st), 0);
        err_puts("sh: subshell stopped, killed\n");
        return 1;
    }
    st
}

#[derive(Clone, Copy)]
struct BranchRes {
    next: usize,
    st: u64,
    control: bool,
}

#[derive(Clone, Copy)]
struct ListRes {
    st: u64,
    next: usize,
    stop: Option<Kw>,
    control: bool,
}

/// Run (or only scan when `exec` is false) a command list over `toks[i..end]`
/// until one of `stops` appears at command position or the range ends.
fn run_list(
    src: &[u8],
    toks: &[RawTok],
    mut i: usize,
    end: usize,
    stops: &[Kw],
    nest: u8,
    exec: bool,
) -> Result<ListRes, &'static str> {
    let mut st = if exec { status() } else { 0 };
    let mut run = true;
    // Pipeline negation (`!`) applies to the next command in the current
    // list item and clears at every list operator.
    let mut negate_next = false;
    loop {
        while i < end && toks[i].kind == RT_SEP {
            i += 1;
        }
        if negate_next {
            // A separator before the negated command (`! ; cmd`) or a stop
            // keyword: the negation has nothing to apply to.
            if i >= end
                || matches!(toks[i].kind, RT_AND | RT_OR | RT_BG | RT_DSEMI | RT_RPAREN)
                || kw_at(src, toks[i]).is_some()
            {
                return Err("syntax error\n");
            }
        }
        if i >= end {
            return Ok(ListRes {
                st,
                next: i,
                stop: None,
                control: false,
            });
        }
        if toks[i].kind == RT_DSEMI {
            if stops.contains(&Kw::Dsemi) {
                return Ok(ListRes {
                    st,
                    next: i,
                    stop: Some(Kw::Dsemi),
                    control: false,
                });
            }
            return Err("syntax error\n");
        }
        if toks[i].kind == RT_RPAREN {
            return Err("syntax error\n");
        }
        if toks[i].kind == RT_LPAREN {
            // Subshell `( list )`: the body runs in a forked child, so
            // variable and `cd` changes never reach the parent. The body
            // itself may contain any compound construct (the matching `)`
            // search below counts nested groups and skips `case` bodies).
            if nest >= MAX_NESTING {
                return Err("too deeply nested\n");
            }
            let close = find_subshell_close(src, toks, i, end)?;
            let body_start = i + 1;
            let _ = run_list(src, toks, body_start, close, &[], nest + 1, false)?;
            let neg = negate_next;
            negate_next = false;
            if exec && run {
                st = run_subshell(src, toks, body_start, close);
                if neg {
                    st = if st == 0 { 1 } else { 0 };
                }
                set_status(st);
                if control_kind() != 0 && !pipeline_child() {
                    // A `return`/`break` inside a subshell child never
                    // propagates (the child's exit handled it); this is the
                    // parent noticing a stale control state, which cannot
                    // happen. Keep the historical behavior: continue.
                    clear_control();
                }
            }
            i = close + 1;
            if i >= end {
                return Ok(ListRes {
                    st,
                    next: i,
                    stop: None,
                    control: false,
                });
            }
            let kind = toks[i].kind;
            match kind {
                RT_SEP => {
                    i += 1;
                    run = true;
                }
                RT_AND | RT_OR => {
                    i += 1;
                    if i >= end
                        || toks[i].kind == RT_SEP
                        || matches!(toks[i].kind, RT_AND | RT_OR | RT_BG | RT_DSEMI)
                    {
                        return Err("syntax error\n");
                    }
                    run = if kind == RT_AND { st == 0 } else { st != 0 };
                }
                _ => return Err("syntax error\n"),
            }
            continue;
        }
        if let Some(k) = kw_at(src, toks[i]) {
            if stops.contains(&k) {
                return Ok(ListRes {
                    st,
                    next: i,
                    stop: Some(k),
                    control: false,
                });
            }
            let r = match k {
                Kw::If => run_if(src, toks, i, end, nest, exec && run)?,
                Kw::For => run_for(src, toks, i, end, nest, exec && run)?,
                Kw::While => run_while(src, toks, i, false, end, nest, exec && run)?,
                Kw::Until => run_while(src, toks, i, true, end, nest, exec && run)?,
                Kw::Case => run_case(src, toks, i, end, nest, exec && run)?,
                _ => return Err("syntax error\n"),
            };
            i = r.next;
            let neg = negate_next;
            negate_next = false;
            if exec && run {
                st = r.st;
                if neg {
                    st = if st == 0 { 1 } else { 0 };
                }
                set_status(st);
                if r.control {
                    return Ok(ListRes {
                        st,
                        next: i,
                        stop: None,
                        control: true,
                    });
                }
            }
            // A compound command must be followed by a separator, a list
            // operator, or the end of the range.
            if i >= end {
                return Ok(ListRes {
                    st,
                    next: i,
                    stop: None,
                    control: false,
                });
            }
            if toks[i].kind == RT_DSEMI {
                if stops.contains(&Kw::Dsemi) {
                    return Ok(ListRes {
                        st,
                        next: i,
                        stop: Some(Kw::Dsemi),
                        control: false,
                    });
                }
                return Err("syntax error\n");
            }
            let kind = toks[i].kind;
            match kind {
                RT_SEP => {
                    i += 1;
                    run = true;
                }
                RT_AND | RT_OR => {
                    i += 1;
                    if i >= end
                        || toks[i].kind == RT_SEP
                        || matches!(toks[i].kind, RT_AND | RT_OR | RT_BG | RT_DSEMI)
                    {
                        return Err("syntax error\n");
                    }
                    if let Some(k2) = kw_at(src, toks[i]) {
                        if !matches!(k2, Kw::If | Kw::For | Kw::While | Kw::Until | Kw::Case) {
                            return Err("syntax error\n");
                        }
                    }
                    run = if kind == RT_AND { st == 0 } else { st != 0 };
                }
                _ => return Err("syntax error\n"),
            }
            continue;
        }
        if toks[i].kind == RT_WORD {
            let w = &src[toks[i].start as usize..toks[i].end as usize];
            if func_header_bool(w) {
                let r = run_func_def(src, toks, i, end, nest, exec && run)?;
                i = r.next;
                if exec && run {
                    st = r.st;
                    set_status(st);
                    if r.control {
                        return Ok(ListRes {
                            st,
                            next: i,
                            stop: None,
                            control: true,
                        });
                    }
                }
                if i >= end {
                    return Ok(ListRes {
                        st,
                        next: i,
                        stop: None,
                        control: false,
                    });
                }
                if toks[i].kind == RT_DSEMI {
                    if stops.contains(&Kw::Dsemi) {
                        return Ok(ListRes {
                            st,
                            next: i,
                            stop: Some(Kw::Dsemi),
                            control: false,
                        });
                    }
                    return Err("syntax error\n");
                }
                let kind = toks[i].kind;
                match kind {
                    RT_SEP => {
                        i += 1;
                        run = true;
                    }
                    RT_AND | RT_OR => {
                        i += 1;
                        if i >= end
                            || toks[i].kind == RT_SEP
                            || matches!(toks[i].kind, RT_AND | RT_OR | RT_BG | RT_DSEMI)
                        {
                            return Err("syntax error\n");
                        }
                        if let Some(k2) = kw_at(src, toks[i]) {
                            if !matches!(k2, Kw::If | Kw::For | Kw::While | Kw::Until | Kw::Case) {
                                return Err("syntax error\n");
                            }
                        }
                        run = if kind == RT_AND { st == 0 } else { st != 0 };
                    }
                    _ => return Err("syntax error\n"),
                }
                continue;
            }
            if w == b"{" {
                // Brace group `{ list; }`: runs in the CURRENT shell (unlike
                // a subshell), so assignments and `cd` persist. `}` must be
                // a separate word after a separator.
                if nest >= MAX_NESTING {
                    return Err("too deeply nested\n");
                }
                let close = find_func_close(src, toks, i, end)?;
                let body_start = i + 1;
                let r = run_list(src, toks, body_start, close, &[], nest + 1, exec && run)?;
                i = close + 1;
                let neg = negate_next;
                negate_next = false;
                if exec && run {
                    st = r.st;
                    if neg {
                        st = if st == 0 { 1 } else { 0 };
                    }
                    set_status(st);
                    if r.control {
                        return Ok(ListRes {
                            st,
                            next: i,
                            stop: None,
                            control: true,
                        });
                    }
                }
                if i >= end {
                    return Ok(ListRes {
                        st,
                        next: i,
                        stop: None,
                        control: false,
                    });
                }
                let kind = toks[i].kind;
                match kind {
                    RT_SEP => {
                        i += 1;
                        run = true;
                    }
                    RT_AND | RT_OR => {
                        i += 1;
                        if i >= end
                            || toks[i].kind == RT_SEP
                            || matches!(toks[i].kind, RT_AND | RT_OR | RT_BG | RT_DSEMI)
                        {
                            return Err("syntax error\n");
                        }
                        run = if kind == RT_AND { st == 0 } else { st != 0 };
                    }
                    _ => return Err("syntax error\n"),
                }
                continue;
            }
            if w == b"}" {
                return Err("syntax error\n");
            }
            if w == b"!" {
                // Pipeline negation at command position: `!` is a reserved
                // word only here (`test ! -z x` and `!str` history keep the
                // word as data). Count consecutive `!`s and set the pending
                // negation (an even count cancels). The next command in this
                // list item -- simple pipeline or compound construct -- runs
                // with its status inverted; the flag clears at every list
                // operator (`;`/`&`/`&&`/`||`), so `! a; b` negates only a.
                let mut bangs = 0usize;
                while i < end && toks[i].kind == RT_WORD && word_is(src, toks[i], b"!") {
                    bangs += 1;
                    i += 1;
                }
                if bangs % 2 == 1 {
                    negate_next = !negate_next;
                }
                // `i` now points past the bang word(s); fall through to the
                // command scan below with the pending negation armed.
            }
        }
        // Simple pipeline/command: everything up to the next list operator.
        if matches!(toks[i].kind, RT_AND | RT_OR | RT_BG) {
            return Err("syntax error\n");
        }
        let start_i = i;
        while i < end && !is_list_op(toks[i].kind) {
            i += 1;
        }
        if i == start_i {
            return Err("syntax error\n");
        }
        let bg = i < end && toks[i].kind == RT_BG;
        // Collect the here-document bodies of this pipeline (up to 4): the
        // `<<` operator's tag word index and the body's byte range on the
        // FULL source (the executor reads the body from `src`, never from
        // the pipeline's own span).
        let mut hdocs = [NO_HDOC; MAX_HDOCS];
        let mut nh = 0usize;
        {
            let mut k = start_i;
            while k < i {
                if toks[k].kind == RT_HEREDOC && nh < MAX_HDOCS {
                    let tag_tok = toks[k + 1];
                    let tag = &src[tag_tok.start as usize..tag_tok.end as usize];
                    if let Some(after) = heredoc_body_end(src, tag_tok.end as usize, tag) {
                        // The body runs from the line after the tag's line to
                        // just before the terminator line.
                        let mut body_start = tag_tok.end as usize;
                        while body_start < src.len() && src[body_start] != b'\n' {
                            body_start += 1;
                        }
                        body_start = (body_start + 1).min(after);
                        let body_end = after.saturating_sub(tag.len() + 1);
                        hdocs[nh] = HdocRef {
                            quoted: tag.contains(&b'\'') || tag.contains(&b'"'),
                            body_start,
                            body_end,
                        };
                        nh += 1;
                    }
                }
                k += 1;
            }
        }
        if exec && run {
            let bs = toks[start_i].start as usize;
            let be = toks[i - 1].end as usize;
            st = if nh > 0 {
                run_command_hdoc(&src[bs..be], src, bg, &hdocs[..nh])
            } else {
                run_command(&src[bs..be], bg)
            };
            if negate_next {
                st = if st == 0 { 1 } else { 0 };
            }
            set_status(st);
            if control_kind() != 0 {
                return Ok(ListRes {
                    st,
                    next: i,
                    stop: None,
                    control: true,
                });
            }
        }
        negate_next = false;
        if i >= end {
            return Ok(ListRes {
                st,
                next: i,
                stop: None,
                control: false,
            });
        }
        if toks[i].kind == RT_DSEMI {
            if stops.contains(&Kw::Dsemi) {
                return Ok(ListRes {
                    st,
                    next: i,
                    stop: Some(Kw::Dsemi),
                    control: false,
                });
            }
            return Err("syntax error\n");
        }
        let kind = toks[i].kind;
        match kind {
            RT_SEP => {
                i += 1;
                run = true;
            }
            RT_BG => {
                i += 1;
                if i < end && matches!(toks[i].kind, RT_AND | RT_OR | RT_BG) {
                    return Err("syntax error\n");
                }
                run = true;
            }
            RT_AND | RT_OR => {
                i += 1;
                if i >= end
                    || toks[i].kind == RT_SEP
                    || matches!(toks[i].kind, RT_AND | RT_OR | RT_BG | RT_DSEMI)
                {
                    return Err("syntax error\n");
                }
                if let Some(k2) = kw_at(src, toks[i]) {
                    if !matches!(k2, Kw::If | Kw::For | Kw::While | Kw::Until | Kw::Case) {
                        return Err("syntax error\n");
                    }
                }
                run = if kind == RT_AND { st == 0 } else { st != 0 };
            }
            _ => return Err("syntax error\n"),
        }
    }
}

/// Expand one raw word (already isolated by the raw lexer) with the same
/// quote/backslash/`$` rules as the simple-command tokenizer, producing bytes
/// and a quoted-character mask. No pathname expansion and no field splitting.
fn expand_word_masked(
    raw: &[u8],
    word: &mut [u8; WORD_BUF],
    mask: &mut [bool; WORD_BUF],
    wlen: &mut usize,
) -> Result<(), &'static str> {
    let mut i = 0usize;
    let mut started = false;
    while i < raw.len() {
        match raw[i] {
            b'\'' => {
                started = true;
                i += 1;
                while i < raw.len() && raw[i] != b'\'' {
                    word_push(word, mask, wlen, raw[i], true)?;
                    i += 1;
                }
                if i == raw.len() {
                    return Err("syntax error\n");
                }
                i += 1;
            }
            b'"' => {
                started = true;
                i += 1;
                while i < raw.len() && raw[i] != b'"' {
                    if raw[i] == b'\\' && i + 1 < raw.len() {
                        let nx = raw[i + 1];
                        if nx == b'$' || nx == b'"' || nx == b'\\' {
                            word_push(word, mask, wlen, nx, true)?;
                            i += 2;
                        } else {
                            word_push(word, mask, wlen, b'\\', true)?;
                            i += 1;
                        }
                    } else if raw[i] == b'$' {
                        i = expand_dollar(raw, i, word, mask, wlen, true, &mut started)?;
                    } else {
                        word_push(word, mask, wlen, raw[i], true)?;
                        i += 1;
                    }
                }
                if i == raw.len() {
                    return Err("syntax error\n");
                }
                i += 1;
            }
            b'\\' => {
                if i + 1 >= raw.len() {
                    return Err("syntax error\n");
                }
                word_push(word, mask, wlen, raw[i + 1], true)?;
                started = true;
                i += 2;
            }
            b'$' => {
                i = expand_dollar(raw, i, word, mask, wlen, false, &mut started)?;
            }
            b => {
                word_push(word, mask, wlen, b, false)?;
                started = true;
                i += 1;
            }
        }
    }
    Ok(())
}

/// Codepoint of one UTF-8 unit (malformed lead bytes use their byte value).
fn unit_cp(unit: &[u8]) -> u32 {
    match ulib::utf8_decode(unit) {
        Some((cp, n)) if n == unit.len() => cp,
        _ => unit.first().copied().unwrap_or(0) as u32,
    }
}

/// Match one `[...]` bracket expression at `pat[start]` against one unit.
/// Returns `(matched, index_after_close)` or `None` when there is no closing
/// `]` (the caller treats `[` as a literal).
fn class_match(pat: &[u8], pmask: &[bool], start: usize, unit: &[u8]) -> Option<(bool, usize)> {
    let mut i = start + 1;
    let mut neg = false;
    if i < pat.len() && !pmask[i] && (pat[i] == b'!' || pat[i] == b'^') {
        neg = true;
        i += 1;
    }
    let cp = unit_cp(unit);
    let mut matched = false;
    let mut first = true;
    while i < pat.len() {
        let b = pat[i];
        let quoted = pmask[i];
        if b == b']' && !quoted && !first {
            return Some((matched != neg, i + 1));
        }
        first = false;
        // Parse one element (literal or range).
        let alen = if quoted && b < 0x80 {
            1
        } else {
            utf8_unit_len(&pat[i..])
        };
        let acp = unit_cp(&pat[i..i + alen]);
        i += alen;
        let mut is_range_end = false;
        let mut bcp = 0u32;
        if i < pat.len() && !pmask[i] && pat[i] == b'-' && i + 1 < pat.len() {
            let nxt = i + 1;
            if !(pat[nxt] == b']' && !pmask[nxt]) {
                let blen = if pmask[nxt] && pat[nxt] < 0x80 {
                    1
                } else {
                    utf8_unit_len(&pat[nxt..])
                };
                bcp = unit_cp(&pat[nxt..nxt + blen]);
                i = nxt + blen;
                is_range_end = true;
            }
        }
        if is_range_end {
            if cp >= acp && cp <= bcp {
                matched = true;
            }
        } else if cp == acp {
            matched = true;
        }
    }
    None
}

/// Case-pattern match: `*`, `?` (one UTF-8 unit), bracket expressions, and
/// quoted characters literal. Case-sensitive; bounded backtracking.
fn case_match(pat: &[u8], pmask: &[bool], text: &[u8]) -> bool {
    let mut p = 0usize;
    let mut n = 0usize;
    let mut star_p: Option<usize> = None;
    let mut star_n = 0usize;
    while n < text.len() {
        if p < pat.len() {
            let c = pat[p];
            if c == b'*' && !pmask[p] {
                while p < pat.len() && pat[p] == b'*' && !pmask[p] {
                    p += 1;
                }
                star_p = Some(p);
                star_n = n;
                continue;
            } else if c == b'?' && !pmask[p] {
                p += 1;
                n += utf8_unit_len(&text[n..]);
                continue;
            } else if c == b'[' && !pmask[p] {
                let ulen = utf8_unit_len(&text[n..]);
                if let Some((m, next)) = class_match(pat, pmask, p, &text[n..n + ulen]) {
                    if m {
                        p = next;
                        n += ulen;
                        continue;
                    }
                } else if pat[p] == text[n] {
                    p += 1;
                    n += 1;
                    continue;
                }
            } else if pat[p] == text[n] {
                p += 1;
                n += 1;
                continue;
            }
        }
        if let Some(sp) = star_p {
            if star_n >= text.len() {
                return false;
            }
            star_n += utf8_unit_len(&text[star_n..]);
            if star_n > text.len() {
                return false;
            }
            n = star_n;
            p = sp;
            continue;
        }
        return false;
    }
    while p < pat.len() && pat[p] == b'*' && !pmask[p] {
        p += 1;
    }
    p == pat.len()
}

/// `case WORD in [(] PAT[|PAT]...) CMDS ;; ... esac`. No fallthrough
/// (`;&`/`;;&` are rejected as syntax errors); clauses run in the current
/// shell, so assignments/cd/functions persist.
fn run_case(
    src: &[u8],
    toks: &[RawTok],
    case_i: usize,
    end: usize,
    nest: u8,
    exec: bool,
) -> Result<BranchRes, &'static str> {
    if nest >= MAX_NESTING {
        return Err("too deeply nested\n");
    }
    let mut i = case_i + 1;
    if i >= end || toks[i].kind != RT_WORD {
        return Err("syntax error\n");
    }
    let word_tok = i;
    i += 1;
    while i < end && toks[i].kind == RT_SEP {
        i += 1;
    }
    if i >= end || !word_is(src, toks[i], b"in") {
        return Err("syntax error\n");
    }
    i += 1;
    let mut case_word = [0u8; WORD_BUF];
    let mut case_mask = [false; WORD_BUF];
    let mut case_len = 0usize;
    let mut word_ready = false;
    let mut matched = false;
    let mut result_st = 0u64;
    loop {
        while i < end && toks[i].kind == RT_SEP {
            i += 1;
        }
        if i >= end {
            return Err("syntax error\n");
        }
        if word_is(src, toks[i], b"esac") {
            return Ok(BranchRes {
                next: i + 1,
                st: if exec { result_st } else { 0 },
                control: false,
            });
        }
        if toks[i].kind == RT_LPAREN {
            i += 1;
        }
        let pat_start = i;
        if i >= end || toks[i].kind != RT_WORD {
            return Err("syntax error\n");
        }
        i += 1;
        while i < end && toks[i].kind == RT_PIPE {
            i += 1;
            if i >= end || toks[i].kind != RT_WORD {
                return Err("syntax error\n");
            }
            i += 1;
        }
        if i >= end || toks[i].kind != RT_RPAREN {
            return Err("syntax error\n");
        }
        let rparen = i;
        i += 1;
        let body_start = i;
        let sb = run_list(
            src,
            toks,
            body_start,
            end,
            &[Kw::Dsemi, Kw::Esac],
            nest + 1,
            false,
        )?;
        let Some(stop_kw) = sb.stop else {
            return Err("syntax error\n");
        };
        let body_end = sb.next;
        if exec && !matched {
            if !word_ready {
                let wraw = &src[toks[word_tok].start as usize..toks[word_tok].end as usize];
                let mut wlen = 0usize;
                expand_word_masked(wraw, &mut case_word, &mut case_mask, &mut wlen)?;
                case_len = wlen;
                word_ready = true;
            }
            let mut j = pat_start;
            let mut hit = false;
            while j < rparen {
                if toks[j].kind == RT_WORD {
                    let praw = &src[toks[j].start as usize..toks[j].end as usize];
                    let mut pw = [0u8; WORD_BUF];
                    let mut pm = [false; WORD_BUF];
                    let mut plen = 0usize;
                    expand_word_masked(praw, &mut pw, &mut pm, &mut plen)?;
                    if case_match(&pw[..plen], &pm, &case_word[..case_len]) {
                        hit = true;
                        break;
                    }
                }
                j += 1;
            }
            if hit {
                matched = true;
                let r = run_list(src, toks, body_start, body_end, &[], nest + 1, true)?;
                result_st = r.st;
                set_status(result_st);
                if r.control {
                    return Ok(BranchRes {
                        next: body_end + 1,
                        st: result_st,
                        control: true,
                    });
                }
            }
        }
        if stop_kw == Kw::Dsemi {
            i = body_end + 1;
            continue;
        } else if stop_kw == Kw::Esac {
            return Ok(BranchRes {
                next: body_end + 1,
                st: if exec { result_st } else { 0 },
                control: false,
            });
        } else {
            return Err("syntax error\n");
        }
    }
}

fn run_if(
    src: &[u8],
    toks: &[RawTok],
    if_i: usize,
    end: usize,
    nest: u8,
    exec: bool,
) -> Result<BranchRes, &'static str> {
    if nest >= MAX_NESTING {
        return Err("too deeply nested\n");
    }
    let cond_start = if_i + 1;
    let sc = run_list(src, toks, cond_start, end, &[Kw::Then], nest + 1, false)?;
    if sc.stop != Some(Kw::Then) {
        return Err("syntax error\n");
    }
    let then_pos = sc.next;
    if !has_tokens(toks, cond_start, then_pos) {
        return Err("syntax error\n");
    }
    let mut cond: Option<(usize, usize)> = Some((cond_start, then_pos));
    let mut body_start = then_pos + 1;
    let mut matched = false;
    let mut result_st = 0u64;
    loop {
        let sb = run_list(
            src,
            toks,
            body_start,
            end,
            &[Kw::Elif, Kw::Else, Kw::Fi],
            nest + 1,
            false,
        )?;
        let Some(stop_kw) = sb.stop else {
            return Err("syntax error\n");
        };
        let body_end = sb.next;
        if exec && !matched {
            match cond {
                Some((cs, ce)) => {
                    let r = run_list(src, toks, cs, ce, &[], nest + 1, true)?;
                    if r.control {
                        return Ok(BranchRes {
                            next: body_end,
                            st: r.st,
                            control: true,
                        });
                    }
                    result_st = r.st;
                    set_status(result_st);
                    if r.st == 0 {
                        matched = true;
                        let b = run_list(src, toks, body_start, body_end, &[], nest + 1, true)?;
                        result_st = b.st;
                        set_status(result_st);
                        if b.control {
                            return Ok(BranchRes {
                                next: body_end,
                                st: result_st,
                                control: true,
                            });
                        }
                    }
                }
                None => {
                    matched = true;
                    let b = run_list(src, toks, body_start, body_end, &[], nest + 1, true)?;
                    result_st = b.st;
                    set_status(result_st);
                    if b.control {
                        return Ok(BranchRes {
                            next: body_end,
                            st: result_st,
                            control: true,
                        });
                    }
                }
            }
        }
        match stop_kw {
            Kw::Elif => {
                let cs = body_end + 1;
                let sc2 = run_list(src, toks, cs, end, &[Kw::Then], nest + 1, false)?;
                if sc2.stop != Some(Kw::Then) {
                    return Err("syntax error\n");
                }
                let tp = sc2.next;
                if !has_tokens(toks, cs, tp) {
                    return Err("syntax error\n");
                }
                cond = Some((cs, tp));
                body_start = tp + 1;
            }
            Kw::Else => {
                let bs = body_end + 1;
                let sc2 = run_list(src, toks, bs, end, &[Kw::Fi], nest + 1, false)?;
                if sc2.stop != Some(Kw::Fi) {
                    return Err("syntax error\n");
                }
                let else_end = sc2.next;
                if exec && !matched {
                    let b = run_list(src, toks, bs, else_end, &[], nest + 1, true)?;
                    result_st = b.st;
                    set_status(result_st);
                    if b.control {
                        return Ok(BranchRes {
                            next: else_end + 1,
                            st: result_st,
                            control: true,
                        });
                    }
                }
                return Ok(BranchRes {
                    next: else_end + 1,
                    st: if exec { result_st } else { 0 },
                    control: false,
                });
            }
            Kw::Fi => {
                if !matched {
                    result_st = 0;
                }
                return Ok(BranchRes {
                    next: body_end + 1,
                    st: if exec { result_st } else { 0 },
                    control: false,
                });
            }
            _ => return Err("syntax error\n"),
        }
    }
}

fn run_for(
    src: &[u8],
    toks: &[RawTok],
    for_i: usize,
    end: usize,
    nest: u8,
    exec: bool,
) -> Result<BranchRes, &'static str> {
    if nest >= MAX_NESTING {
        return Err("too deeply nested\n");
    }
    let mut i = for_i + 1;
    if i >= end || toks[i].kind != RT_WORD {
        return Err("syntax error\n");
    }
    let name_tok = i;
    i += 1;
    if i >= end || !word_is(src, toks[i], b"in") {
        return Err("syntax error\n");
    }
    i += 1;
    let words_start = i;
    while i < end && toks[i].kind == RT_WORD {
        i += 1;
    }
    let words_end = i;
    if i >= end || toks[i].kind != RT_SEP {
        return Err("syntax error\n");
    }
    while i < end && toks[i].kind == RT_SEP {
        i += 1;
    }
    if i >= end || !word_is(src, toks[i], b"do") {
        return Err("syntax error\n");
    }
    let do_pos = i;
    let body_start = do_pos + 1;
    let sb = run_list(src, toks, body_start, end, &[Kw::Done], nest + 1, false)?;
    if sb.stop != Some(Kw::Done) {
        return Err("syntax error\n");
    }
    let body_end = sb.next;
    let after = body_end + 1;
    if !exec {
        return Ok(BranchRes {
            next: after,
            st: 0,
            control: false,
        });
    }
    let name = &src[toks[name_tok].start as usize..toks[name_tok].end as usize];
    if !valid_var_name(name) {
        return Err("bad variable name\n");
    }
    let mut word_buf = [0u8; TOK_BUF];
    let mut wstarts = [0usize; MAX_TOK];
    let mut wends = [0usize; MAX_TOK];
    let nwords = if words_end > words_start {
        let bs = toks[words_start].start as usize;
        let be = toks[words_end - 1].end as usize;
        tokenize(&src[bs..be], &mut word_buf, &mut wstarts, &mut wends)?
    } else {
        0
    };
    let old_depth = loop_depth();
    set_loop_depth(old_depth + 1);
    let mut st = 0u64;
    let mut ctrl = false;
    let mut k = 0usize;
    while k < nwords {
        let w = &word_buf[wstarts[k]..wends[k]];
        if !set_var(name, w) {
            err_puts("sh: cannot assign variable\n");
            st = 1;
            break;
        }
        let r = match run_list(src, toks, body_start, body_end, &[], nest + 1, true) {
            Ok(r) => r,
            Err(e) => {
                set_loop_depth(old_depth);
                return Err(e);
            }
        };
        st = r.st;
        set_status(st);
        if r.control {
            let kind = control_kind();
            if kind == CONTROL_RETURN {
                ctrl = true;
                break;
            }
            let levels = control_levels();
            if levels > 1 {
                set_control_levels(levels - 1);
                ctrl = true;
                break;
            }
            clear_control();
            if kind == CONTROL_BREAK {
                break;
            }
            k += 1;
            continue;
        }
        k += 1;
    }
    set_loop_depth(old_depth);
    set_status(st);
    Ok(BranchRes {
        next: after,
        st,
        control: ctrl,
    })
}

fn run_while(
    src: &[u8],
    toks: &[RawTok],
    kw_i: usize,
    until: bool,
    end: usize,
    nest: u8,
    exec: bool,
) -> Result<BranchRes, &'static str> {
    if nest >= MAX_NESTING {
        return Err("too deeply nested\n");
    }
    let cond_start = kw_i + 1;
    let sc = run_list(src, toks, cond_start, end, &[Kw::Do], nest + 1, false)?;
    if sc.stop != Some(Kw::Do) {
        return Err("syntax error\n");
    }
    let do_pos = sc.next;
    if !has_tokens(toks, cond_start, do_pos) {
        return Err("syntax error\n");
    }
    let body_start = do_pos + 1;
    let sb = run_list(src, toks, body_start, end, &[Kw::Done], nest + 1, false)?;
    if sb.stop != Some(Kw::Done) {
        return Err("syntax error\n");
    }
    let body_end = sb.next;
    let after = body_end + 1;
    if !exec {
        return Ok(BranchRes {
            next: after,
            st: 0,
            control: false,
        });
    }
    let old_depth = loop_depth();
    set_loop_depth(old_depth + 1);
    let mut result_st = 0u64;
    let mut ctrl = false;
    loop {
        let c = match run_list(src, toks, cond_start, do_pos, &[], nest + 1, true) {
            Ok(r) => r,
            Err(e) => {
                set_loop_depth(old_depth);
                return Err(e);
            }
        };
        if c.control {
            let kind = control_kind();
            if kind == CONTROL_RETURN {
                ctrl = true;
                break;
            }
            let levels = control_levels();
            if levels > 1 {
                set_control_levels(levels - 1);
                ctrl = true;
                break;
            }
            clear_control();
            if kind == CONTROL_BREAK {
                break;
            }
            continue;
        }
        set_status(c.st);
        let truth = if until { c.st != 0 } else { c.st == 0 };
        if !truth {
            break;
        }
        let b = match run_list(src, toks, body_start, body_end, &[], nest + 1, true) {
            Ok(r) => r,
            Err(e) => {
                set_loop_depth(old_depth);
                return Err(e);
            }
        };
        result_st = b.st;
        set_status(result_st);
        if b.control {
            let kind = control_kind();
            if kind == CONTROL_RETURN {
                ctrl = true;
                break;
            }
            let levels = control_levels();
            if levels > 1 {
                set_control_levels(levels - 1);
                ctrl = true;
                break;
            }
            clear_control();
            if kind == CONTROL_BREAK {
                break;
            }
            continue;
        }
    }
    set_loop_depth(old_depth);
    set_status(result_st);
    Ok(BranchRes {
        next: after,
        st: result_st,
        control: ctrl,
    })
}

/// A source of physical shell lines: in-memory text (eval/command
/// substitution) or a file read through a 1 KiB ScriptReader.
#[allow(clippy::large_enum_variant)]
enum LineSource<'a> {
    Mem { data: &'a [u8], pos: usize },
    File { sc: ScriptReader<'a> },
}

impl<'a> LineSource<'a> {
    /// Next raw line (without LF; CR kept for Mem, stripped by ScriptReader)
    /// into `out`; the bool is true when a file line was too long.
    fn next_line(&mut self, out: &mut [u8; CMD_BUF]) -> Option<(usize, bool)> {
        match self {
            LineSource::Mem { data, pos } => {
                if *pos >= data.len() {
                    return None;
                }
                let start = *pos;
                let mut end = start;
                while end < data.len() && data[end] != b'\n' {
                    end += 1;
                }
                let mut n = end - start;
                let mut too = false;
                if n > CMD_BUF {
                    n = CMD_BUF;
                    too = true;
                }
                out[..n].copy_from_slice(&data[start..start + n]);
                *pos = if end < data.len() { end + 1 } else { end };
                Some((n, too))
            }
            LineSource::File { sc } => {
                let mut tmp = [0u8; LINE_BUF];
                let (n, too) = sc.line(&mut tmp)?;
                out[..n].copy_from_slice(&tmp[..n]);
                Some((n, too))
            }
        }
    }

    fn too_long(&self) {
        match self {
            LineSource::Mem { .. } => err_puts("sh: eval: line too long\n"),
            LineSource::File { sc } => {
                err_write(b"sh: ");
                err_write(sc.path.to_bytes());
                err_puts(": line too long\n");
            }
        }
    }
}

/// Execute one complete logical line (comment stripped, non-blank) that may
/// be a simple list or a single-line compound command.
fn exec_line_from_tokens(line: &[u8], rtoks: &[RawTok], ntoks: usize, preserve: bool) -> u64 {
    let (depth, saw) = scan_depth(line, &rtoks[..ntoks]);
    if !saw && depth <= 0 {
        let mut list = [ListItem {
            start: 0,
            end: 0,
            background: false,
            next: Sep::End,
        }; MAX_LIST];
        let nlist = match split_list(line, &mut list) {
            Ok(n) => n,
            Err(msg) => {
                err_write(b"sh: ");
                err_puts(msg);
                return 1;
            }
        };
        if nlist == 0 {
            return status();
        }
        let mut st = status();
        let mut j = 0;
        while j < nlist {
            let item = &list[j];
            let run = j == 0
                || match list[j - 1].next {
                    Sep::Semi => true,
                    Sep::And => st == 0,
                    Sep::Or => st != 0,
                    Sep::End => false,
                };
            if run {
                st = run_command(&line[item.start..item.end], item.background);
                set_status(st);
                if control_kind() != 0 {
                    break;
                }
            }
            j += 1;
        }
        st
    } else {
        run_compound_ctx(line, &rtoks[..ntoks], preserve)
    }
}

/// `run_compound` for eval/source/substitution: `preserve` keeps the caller's
/// loop depth and pending control state (so `eval break` or a sourced
/// script's `break` reaches the enclosing loop); false is a subshell-like
/// fresh context.
fn run_compound_ctx(src: &[u8], toks: &[RawTok], preserve: bool) -> u64 {
    let saved_depth = loop_depth();
    if !preserve {
        clear_control();
        set_loop_depth(0);
    }
    let res = run_list(src, toks, 0, toks.len(), &[], 0, true);
    if !preserve {
        set_loop_depth(saved_depth);
    }
    match res {
        Ok(r) => {
            if r.stop.is_some() {
                err_puts("sh: syntax error\n");
                1
            } else {
                r.st
            }
        }
        Err(msg) => {
            err_write(b"sh: ");
            err_puts(msg);
            1
        }
    }
}

/// Execute all lines from `src` (eval/source/command substitution body),
/// reusing the main loop's comment stripping and compound accumulation.
fn run_text_source(src: &mut LineSource, preserve: bool, consume_return: bool) -> u64 {
    let mut st = 0u64;
    let mut line_buf = [0u8; CMD_BUF];
    let mut cmd_buf = [0u8; CMD_BUF];
    let mut rtoks = [NO_RTOK; MAX_RTOK];
    loop {
        // Command boundary: run a pending trap (the handler only marks the
        // signal; the text runs between commands so the interrupted frame's
        // state stays intact).
        drain_traps();
        let len;
        loop {
            match src.next_line(&mut line_buf) {
                None => return st,
                Some((n, too)) => {
                    if too {
                        src.too_long();
                        continue;
                    }
                    let clen = comment_len(&line_buf[..n]);
                    if is_blank(&line_buf[..clen]) {
                        continue;
                    }
                    len = clen;
                    break;
                }
            }
        }
        let ntoks = match raw_tokenize(&line_buf[..len], &mut rtoks) {
            Ok(n) => n,
            Err(msg) => {
                err_write(b"sh: ");
                err_puts(msg);
                set_status(1);
                st = 1;
                continue;
            }
        };
        let (depth, saw) = scan_depth(&line_buf[..len], &rtoks[..ntoks]);
        if !saw && depth <= 0 {
            st = exec_line_from_tokens(&line_buf[..len], &rtoks, ntoks, preserve);
            set_status(st);
        } else {
            if len + 1 > MAX_CMD {
                err_puts("sh: command too long\n");
                set_status(1);
                st = 1;
                continue;
            }
            cmd_buf[..len].copy_from_slice(&line_buf[..len]);
            cmd_buf[len] = b'\n';
            let mut cmd_len = len + 1;
            let mut last_ntoks = ntoks;
            let mut aborted = false;
            loop {
                last_ntoks = match raw_tokenize(&cmd_buf[..cmd_len], &mut rtoks) {
                    Ok(n) => n,
                    Err(msg) => {
                        err_write(b"sh: ");
                        err_puts(msg);
                        set_status(1);
                        st = 1;
                        aborted = true;
                        break;
                    }
                };
                let (d, _) = scan_depth(&cmd_buf[..cmd_len], &rtoks[..last_ntoks]);
                if d <= 0 {
                    break;
                }
                // Inside an open here-document body: the continuation line
                // is raw (no comment strip or blank skip; the terminator
                // line is the tag word alone).
                let in_heredoc = last_ntoks >= 2
                    && rtoks[last_ntoks - 2].kind == RT_HEREDOC
                    && rtoks[last_ntoks - 1].kind == RT_WORD
                    && heredoc_body_end(
                        &cmd_buf[..cmd_len],
                        rtoks[last_ntoks - 1].end as usize,
                        &cmd_buf[rtoks[last_ntoks - 1].start as usize
                            ..rtoks[last_ntoks - 1].end as usize],
                    )
                    .is_none();
                match src.next_line(&mut line_buf) {
                    None => {
                        err_puts("sh: syntax error\n");
                        set_status(1);
                        st = 1;
                        aborted = true;
                        break;
                    }
                    Some((n, too)) => {
                        if too {
                            src.too_long();
                            continue;
                        }
                        let clen = if in_heredoc {
                            n
                        } else {
                            let c = comment_len(&line_buf[..n]);
                            if is_blank(&line_buf[..c]) {
                                continue;
                            }
                            c
                        };
                        if cmd_len + clen + 1 > MAX_CMD {
                            err_puts("sh: command too long\n");
                            set_status(1);
                            st = 1;
                            aborted = true;
                            break;
                        }
                        cmd_buf[cmd_len..cmd_len + clen].copy_from_slice(&line_buf[..clen]);
                        cmd_len += clen;
                        cmd_buf[cmd_len] = b'\n';
                        cmd_len += 1;
                    }
                }
            }
            if aborted {
                continue;
            }
            st = run_compound_ctx(&cmd_buf[..cmd_len], &rtoks[..last_ntoks], preserve);
            set_status(st);
        }
        if control_kind() != 0 {
            if control_kind() == CONTROL_RETURN && consume_return {
                let v = control_levels();
                clear_control();
                set_status(v);
                return v;
            }
            return st;
        }
    }
}

/// Run `$(...)` in a forked child, capture stdout (stderr passes through),
/// strip trailing newlines and return (length, child status).
fn capture_command_subst(
    inner: &[u8],
    out: &mut [u8; SUBST_MAX],
) -> Result<(usize, u64), &'static str> {
    let Some((rd, wr)) = pipe_flags(O_CLOEXEC) else {
        return Err("cannot create a pipe\n");
    };
    let child = fork();
    if child < 0 {
        close(rd);
        close(wr);
        return Err("cannot fork\n");
    }
    if child == 0 {
        close(rd);
        dup2(wr, STDOUT_FILENO);
        close(wr);
        set_pipeline_child();
        set_diag_stderr();
        set_subst_depth(subst_depth() + 1);
        set_loop_depth(0);
        clear_control();
        let mut src = LineSource::Mem {
            data: inner,
            pos: 0,
        };
        let mut st = run_text_source(&mut src, false, false);
        if control_kind() == CONTROL_RETURN {
            st = control_levels();
        }
        clear_control();
        exit(st)
    }
    close(wr);
    let mut stored = 0usize;
    let mut overflow = false;
    let mut nul = false;
    let mut read_err = false;
    let mut buf = [0u8; 1024];
    loop {
        let n = read(rd, &mut buf);
        if n < 0 {
            read_err = true;
            break;
        }
        if n == 0 {
            break;
        }
        let mut k = 0;
        while k < n as usize {
            let b = buf[k];
            if b == 0 {
                nul = true;
            } else if stored < SUBST_MAX {
                out[stored] = b;
                stored += 1;
            } else if b != b'\n' {
                overflow = true;
            }
            k += 1;
        }
    }
    close(rd);
    let mut stbuf = 0u64;
    let r = wait_flags(child as u64, Some(&mut stbuf), 0);
    let status = if r == child as i64 { stbuf } else { 1 };
    if read_err {
        return Err("command substitution: read error\n");
    }
    if overflow {
        return Err("command substitution too long\n");
    }
    if nul {
        return Err("command substitution: NUL byte\n");
    }
    while stored > 0 && out[stored - 1] == b'\n' {
        stored -= 1;
    }
    Ok((stored, status))
}

fn run_eval(argv: &[&CStr]) -> u64 {
    if argv.len() == 1 {
        return 0;
    }
    let mut buf = [0u8; CMD_BUF];
    let mut len = 0usize;
    let mut i = 1usize;
    while i < argv.len() {
        if i > 1 {
            if len >= MAX_CMD {
                err_puts("sh: eval: command too long\n");
                return 1;
            }
            buf[len] = b' ';
            len += 1;
        }
        let a = argv[i].to_bytes();
        if len + a.len() > MAX_CMD {
            err_puts("sh: eval: command too long\n");
            return 1;
        }
        buf[len..len + a.len()].copy_from_slice(a);
        len += a.len();
        i += 1;
    }
    let mut src = LineSource::Mem {
        data: &buf[..len],
        pos: 0,
    };
    run_text_source(&mut src, true, false)
}

fn run_source(cmd: &[u8], argv: &[&CStr]) -> u64 {
    if argv.len() < 2 {
        err_write(b"sh: ");
        err_write(cmd);
        err_puts(": usage: source FILE [ARGS...]\n");
        return 1;
    }
    if source_depth() >= SOURCE_MAX {
        report(cmd, "too deeply nested\n");
        return 1;
    }
    let path = argv[1];
    let mut st = Stat { size: 0, kind: 0 };
    if stat(path, &mut st) < 0 {
        report_arg(cmd, path.to_bytes(), "not found\n");
        return 1;
    }
    if st.kind == KIND_DIR as u64 {
        report_arg(cmd, path.to_bytes(), "is a directory\n");
        return 1;
    }
    let fd = open_cstr(path, O_RDONLY | O_CLOEXEC);
    if fd < 0 {
        report_arg(cmd, path.to_bytes(), "cannot open\n");
        return 1;
    }
    // Positional frame: `source FILE ARGS...` runs the text with `$1`.. =
    // ARGS (extra arguments beyond 9 are counted but not addressable) and
    // `$0` = the sourced path. The caller's frame is restored afterwards.
    let depth = source_depth() as usize;
    let saved = *cur_pos();
    let mut frame = NO_POS;
    let pname = path.to_bytes();
    let name_len = pname.len().min(FUNC_NAME_MAX);
    frame.name_len = name_len as u8;
    frame.name[..name_len].copy_from_slice(&pname[..name_len]);
    let nargs = argv.len().saturating_sub(2);
    frame.argc = nargs.min(255) as u8;
    frame.n = nargs.min(POS_MAX) as u8;
    let mut k = 0usize;
    while k < frame.n as usize {
        let b = argv[k + 2].to_bytes();
        if b.len() > POS_ARG_MAX {
            err_puts("sh: source argument too long\n");
            *cur_pos() = saved;
            let _ = close(fd as u64);
            return 1;
        }
        frame.lens[k] = b.len() as u16;
        frame.vals[k][..b.len()].copy_from_slice(b);
        k += 1;
    }
    source_pos()[depth] = frame;
    source_push(func_depth());
    let mut src = LineSource::File {
        sc: ScriptReader {
            fd: fd as u64,
            path,
            buf: [0; SCRIPT_CHUNK],
            pos: 0,
            len: 0,
            eof: false,
        },
    };
    let res = run_text_source(&mut src, true, true);
    source_pop();
    source_pos()[depth] = saved;
    let _ = close(fd as u64);
    res
}

fn run_compound(src: &[u8], toks: &[RawTok]) -> u64 {
    clear_control();
    let saved_depth = loop_depth();
    set_loop_depth(0);
    let res = run_list(src, toks, 0, toks.len(), &[], 0, true);
    set_loop_depth(saved_depth);
    clear_control();
    match res {
        Ok(r) => {
            if r.stop.is_some() {
                err_puts("sh: syntax error\n");
                1
            } else {
                r.st
            }
        }
        Err(msg) => {
            err_write(b"sh: ");
            err_puts(msg);
            1
        }
    }
}

/// Tokenize, expand variables/globs and run one list command. `set -x`
/// traces the command here (one write), `set -e` exits on a nonzero status
/// unless the caller set `errexit_exempt` for this command (a condition).
fn run_command(raw: &[u8], background: bool) -> u64 {
    run_command_ex(raw, background, false)
}

fn run_command_ex(raw: &[u8], background: bool, errexit_exempt: bool) -> u64 {
    let mut tok_buf = [0u8; TOK_BUF];
    let mut starts = [0usize; MAX_TOK];
    let mut ends = [0usize; MAX_TOK];
    clear_subst_status();
    let mut ntok = match tokenize(raw, &mut tok_buf, &mut starts, &mut ends) {
        Ok(n) => n,
        Err(msg) => {
            err_write(b"sh: ");
            err_puts(msg);
            return 1;
        }
    };
    if ntok == 0 {
        return 0;
    }
    if set_x() && ntok > 0 {
        // Trace: `+ word word ...` in one stderr write (no interleaving).
        let mut line = [0u8; 512];
        let mut len = 0usize;
        line[len] = b'+';
        len += 1;
        let mut k = 0usize;
        while k < ntok && len + 1 < line.len() {
            let w = &tok_buf[starts[k]..ends[k]];
            if len + w.len() + 1 >= line.len() {
                break;
            }
            if k > 0 {
                line[len] = b' ';
                len += 1;
            }
            line[len..len + w.len()].copy_from_slice(w);
            len += w.len();
            k += 1;
        }
        line[len] = b'\n';
        len += 1;
        let _ = write_all(STDERR_FILENO, &line[..len]);
    }
    match apply_assignments(&tok_buf, &mut starts, &mut ends, &mut ntok) {
        Some(true) => {
            if subst_seen() {
                let s = subst_status();
                set_status(s);
                if set_e() && s != 0 && !errexit_exempt {
                    errexit_exit(s);
                }
                return s;
            }
            return status();
        }
        Some(false) => {}
        None => {
            err_puts("sh: cannot assign variable\n");
            return 1;
        }
    }
    let st = match parse(&tok_buf, &starts, &ends, ntok) {
        Ok(p) => run_line(&tok_buf, &starts, &ends, &p, background),
        Err(msg) => {
            err_write(b"sh: ");
            err_puts(msg);
            1
        }
    };
    if set_e() && st != 0 && !errexit_exempt && !background {
        // A background launch reports its own status later; -e does not
        // fire on it (POSIX).
        errexit_exit(st);
    }
    st
}

/// `set -e` termination: print nothing extra (the command already reported
/// its failure) and exit with the status. In a forked child only that child
/// exits (sh_quit handles the pipeline-child guard).
fn errexit_exit(st: u64) -> ! {
    sh_quit(st)
}
/// Expand one here-document body: `$NAME`/`${NAME}`/`$?`/`$@`-join (the
/// expand_dollar rules) unless the tag was quoted. The result keeps the
/// body's own newlines; `HDOC_MAX` bounds it.
fn expand_heredoc(
    full: &[u8],
    h: &HdocRef,
    out: &mut [u8; HDOC_MAX],
) -> Result<usize, &'static str> {
    let body = &full[h.body_start..h.body_end];
    let mut olen = 0usize;
    if h.quoted {
        if body.len() > HDOC_MAX {
            return Err("here-document too long\n");
        }
        out[..body.len()].copy_from_slice(body);
        return Ok(body.len());
    }
    // Reuse the tokenizer's expansion loop, unquoted, with word boundaries
    // disabled (the body is one blob; only `$...` sequences are special).
    let mut i = 0usize;
    while i < body.len() {
        if body[i] == b'$' && i + 1 < body.len() {
            let mut tmp = [0u8; WORD_BUF];
            let mut tmask = [false; WORD_BUF];
            let mut tlen = 0usize;
            let mut started = false;
            // Determine the end of the `$` construct the same way
            // expand_dollar does, by scanning ahead for the forms we accept.
            if body[i + 1] == b'(' {
                // No command substitution/arith in a heredoc body.
            } else {
                let next = expand_dollar(
                    body,
                    i,
                    &mut tmp,
                    &mut tmask,
                    &mut tlen,
                    false,
                    &mut started,
                )?;
                if olen + tlen > HDOC_MAX {
                    return Err("here-document too long\n");
                }
                out[olen..olen + tlen].copy_from_slice(&tmp[..tlen]);
                olen += tlen;
                i = next;
                continue;
            }
        }
        if olen == HDOC_MAX {
            return Err("here-document too long\n");
        }
        out[olen] = body[i];
        olen += 1;
        i += 1;
    }
    Ok(olen)
}

/// Run one list command that carries here-documents: expand every body,
/// concatenate them in source order into one stream (a simplified
/// divergence: multiple `<<` on one line feed ONE stdin stream, not one per
/// redirection), feed it through a pipe whose write end lives in a forked
/// writer child (so EOF arrives even while a builtin still reads), and run
/// the command with that pipe as fd 0.
fn run_command_hdoc(raw: &[u8], full: &[u8], background: bool, hdocs: &[HdocRef]) -> u64 {
    // One buffer: the bodies concatenated in order (HDOC_MAX bounds the
    // total, not each body).
    let mut body = [0u8; HDOC_MAX];
    let mut blen = 0usize;
    for h in hdocs {
        let mut piece = [0u8; HDOC_MAX];
        match expand_heredoc(full, h, &mut piece) {
            Ok(n) => {
                if blen + n > HDOC_MAX {
                    err_puts("sh: here-document too long\n");
                    return 1;
                }
                body[blen..blen + n].copy_from_slice(&piece[..n]);
                blen += n;
            }
            Err(msg) => {
                err_write(b"sh: ");
                err_puts(msg);
                return 1;
            }
        }
    }
    let Some((rd, wr)) = pipe_flags(O_CLOEXEC) else {
        err_puts("sh: cannot create a pipe\n");
        return 1;
    };
    let writer = fork();
    if writer < 0 {
        close(rd);
        close(wr);
        err_puts("sh: cannot fork\n");
        return 1;
    }
    if writer == 0 {
        close(rd);
        set_pipeline_child();
        let ok = write_all(wr, &body[..blen]);
        exit(if ok { 0 } else { 1 })
    }
    close(wr);
    // fd 0 = the heredoc stream for the whole command (the command's own
    // `< file` redirection, if any, still wins: `open_redirs` applies it on
    // top of this base).
    let saved_in = save_fd(STDIN_FILENO);
    dup2(rd, STDIN_FILENO);
    close(rd);
    let st = run_command(raw, background);
    restore_redir(saved_in, STDIN_FILENO);
    // Reap the writer (a zombie would hold a process slot).
    let mut wst = 0u64;
    let _ = wait_flags(writer as u64, Some(&mut wst), 0);
    st
}

/// Guard so an `exit` INSIDE an EXIT-trap command cannot recurse.
static mut EXIT_TRAP_RUNNING: bool = false;

fn exit_trap_running() -> bool {
    unsafe { core::ptr::read(&raw const EXIT_TRAP_RUNNING) }
}

fn set_exit_trap_running(on: bool) {
    unsafe { core::ptr::write(&raw mut EXIT_TRAP_RUNNING, on) };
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
    let mut expanded = [0u8; HIST_BUF];
    let mut cmd_buf = [0u8; CMD_BUF];
    let mut rtoks = [NO_RTOK; MAX_RTOK];
    let mut list = [ListItem {
        start: 0,
        end: 0,
        background: false,
        next: Sep::End,
    }; MAX_LIST];
    let script_path = if argc >= 2 && unsafe { arg(argv, 1) }.to_bytes() != b"-c" {
        Some(unsafe { arg(argv, 1) })
    } else {
        None
    };
    // `sh -c 'command' [name [arg...]]`: run the inline text through the
    // script engine with `$0` = name (default `sh`) and `$1`.. = the rest,
    // then exit with the last command's status. argc == 2 (`sh -c` with no
    // text) is a usage error.
    let cmd_mode = argc >= 2 && script_path.is_none();
    if cmd_mode && argc < 3 {
        err_puts("usage: sh -c command [name [arg...]]\n");
        exit(2);
    }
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
    // Top-level positional parameters: `sh FILE arg...` sets `$0` = FILE and
    // `$1`.. = arg...; `sh -c TEXT NAME ARG...` sets `$0` = NAME and `$1`.. =
    // ARG...; the interactive shell keeps the empty frame (`$0` = `sh`).
    if cmd_mode {
        let mut frame = NO_POS;
        let name = if argc >= 4 {
            unsafe { arg(argv, 3) }.to_bytes()
        } else {
            b"sh"
        };
        let name_len = name.len().min(FUNC_NAME_MAX);
        frame.name_len = name_len as u8;
        frame.name[..name_len].copy_from_slice(&name[..name_len]);
        let nargs = argc.saturating_sub(4);
        frame.argc = nargs.min(255) as u8;
        frame.n = nargs.min(POS_MAX) as u8;
        let mut k = 0usize;
        while k < frame.n as usize {
            let b = unsafe { arg(argv, k + 4) }.to_bytes();
            if b.len() > POS_ARG_MAX {
                err_puts("sh: argument too long\n");
                exit(1);
            }
            frame.lens[k] = b.len() as u16;
            frame.vals[k][..b.len()].copy_from_slice(b);
            k += 1;
        }
        *base_pos() = frame;
    } else if script_path.is_some() {
        let mut frame = NO_POS;
        // `$0` stays `sh` in script mode (the historical contract the
        // tests assert); the script path is not exposed through `$0`.
        frame.name_len = 2;
        frame.name[..2].copy_from_slice(b"sh");
        let nargs = argc.saturating_sub(2);
        frame.argc = nargs.min(255) as u8;
        frame.n = nargs.min(POS_MAX) as u8;
        let mut k = 0usize;
        while k < frame.n as usize {
            let b = unsafe { arg(argv, k + 2) }.to_bytes();
            if b.len() > POS_ARG_MAX {
                err_puts("sh: argument too long\n");
                exit(1);
            }
            frame.lens[k] = b.len() as u16;
            frame.vals[k][..b.len()].copy_from_slice(b);
            k += 1;
        }
        *base_pos() = frame;
    }
    load_env();
    load_config();
    if script.is_none() && !cmd_mode {
        maybe_start_supervisor(true);
        puts("sh: type 'help' for commands, 'exit' for the kernel shell\n");
    }
    if cmd_mode {
        // Inline text mode: the text is the second argument; run it with the
        // fresh-context rules of a script (loop state, control cleared).
        let text = unsafe { arg(argv, 2) }.to_bytes();
        if text.len() > CMD_BUF {
            err_puts("sh: command too long\n");
            exit(1);
        }
        let mut body = [0u8; CMD_BUF];
        body[..text.len()].copy_from_slice(text);
        let mut src = LineSource::Mem {
            data: &body,
            pos: 0,
        };
        let st = run_text_source(&mut src, false, false);
        sh_quit(st)
    }
    loop {
        reap_jobs();
        drain_traps();
        let len = match script.as_mut() {
            Some(sc) => match sc.next_visible_line(&mut buf) {
                Some(n) => n,
                None => {
                    // EOF ends the script with the last executed command's
                    // status (0 when none ran / all succeeded). `exit` is a
                    // builtin that terminates before this point, so it wins
                    // and prints no done marker.
                    let st = status();
                    script_done(sc.path);
                    sh_quit(st)
                }
            },
            None => {
                print_prompt();
                match read_line(&mut buf) {
                    Input::Line(len) => len,
                    Input::Interrupted => continue,
                    Input::Eof => sh_quit(0),
                }
            }
        };
        let clen = comment_len(&buf[..len]);
        if is_blank(&buf[..clen]) {
            continue;
        }
        let elen = match history_expand(&buf[..clen], &mut expanded) {
            Ok(n) => n,
            Err(msg) => {
                err_write(b"sh: ");
                err_puts(msg);
                set_status(1);
                continue;
            }
        };
        if !is_blank(&expanded[..elen]) && !history_only(&expanded[..elen]) {
            hist_add(&expanded[..elen]);
        }
        let mut ntoks = match raw_tokenize(&expanded[..elen], &mut rtoks) {
            Ok(n) => n,
            Err(msg) => {
                err_write(b"sh: ");
                err_puts(msg);
                set_status(1);
                continue;
            }
        };
        let (first_depth, saw_keyword) = scan_depth(&expanded[..elen], &rtoks[..ntoks]);
        if !saw_keyword && first_depth <= 0 {
            // Existing single-line path (including the MAX_LIST limit and
            // its exact error messages).
            let nlist = match split_list(&expanded[..elen], &mut list) {
                Ok(n) => n,
                Err(msg) => {
                    err_write(b"sh: ");
                    err_puts(msg);
                    set_status(1);
                    continue;
                }
            };
            if nlist == 0 {
                continue;
            }
            let mut st = status();
            let mut j = 0;
            while j < nlist {
                let item = &list[j];
                let run = j == 0
                    || match list[j - 1].next {
                        Sep::Semi => true,
                        Sep::And => st == 0,
                        Sep::Or => st != 0,
                        Sep::End => false,
                    };
                if run {
                    st = run_command(&expanded[item.start..item.end], item.background);
                    set_status(st);
                }
                j += 1;
            }
            continue;
        }
        // Compound command (possibly continued over more physical lines).
        if elen + 1 > MAX_CMD {
            err_puts("sh: command too long\n");
            set_status(1);
            continue;
        }
        cmd_buf[..elen].copy_from_slice(&expanded[..elen]);
        cmd_buf[elen] = b'\n';
        let mut cmd_len = elen + 1;
        let mut aborted = false;
        loop {
            ntoks = match raw_tokenize(&cmd_buf[..cmd_len], &mut rtoks) {
                Ok(n) => n,
                Err(msg) => {
                    err_write(b"sh: ");
                    err_puts(msg);
                    set_status(1);
                    aborted = true;
                    break;
                }
            };
            let (depth, _) = scan_depth(&cmd_buf[..cmd_len], &rtoks[..ntoks]);
            if depth <= 0 {
                break;
            }
            // Inside an open here-document body: the continuation line is
            // RAW (no comment strip, blank skip, history expansion or
            // recording; the terminator line is the tag word alone).
            let in_heredoc = ntoks >= 2
                && rtoks[ntoks - 2].kind == RT_HEREDOC
                && rtoks[ntoks - 1].kind == RT_WORD
                && heredoc_body_end(
                    &cmd_buf[..cmd_len],
                    rtoks[ntoks - 1].end as usize,
                    &cmd_buf[rtoks[ntoks - 1].start as usize..rtoks[ntoks - 1].end as usize],
                )
                .is_none();
            let cont_len = match script.as_mut() {
                // A heredoc body line is raw: read it through `line` (no
                // comment skipping, no `$ line` transcript).
                Some(sc) => {
                    if in_heredoc {
                        match sc.line(&mut buf) {
                            Some((n, too)) => {
                                if too {
                                    sc.line_too_long();
                                    continue;
                                }
                                n
                            }
                            None => {
                                err_puts("sh: syntax error\n");
                                set_status(1);
                                script_done(sc.path);
                                sh_quit(1);
                            }
                        }
                    } else {
                        match sc.next_visible_line(&mut buf) {
                            Some(n) => n,
                            None => {
                                err_puts("sh: syntax error\n");
                                set_status(1);
                                script_done(sc.path);
                                sh_quit(1);
                            }
                        }
                    }
                }
                None => {
                    puts(">> ");
                    match read_line(&mut buf) {
                        Input::Line(n) => n,
                        Input::Interrupted => {
                            aborted = true;
                            break;
                        }
                        Input::Eof => {
                            err_puts("sh: syntax error\n");
                            set_status(1);
                            sh_quit(1);
                        }
                    }
                }
            };
            let cel = if in_heredoc {
                cont_len
            } else {
                let cclen = comment_len(&buf[..cont_len]);
                if is_blank(&buf[..cclen]) {
                    continue;
                }
                match history_expand(&buf[..cclen], &mut expanded) {
                    Ok(n) => n,
                    Err(msg) => {
                        err_write(b"sh: ");
                        err_puts(msg);
                        set_status(1);
                        aborted = true;
                        break;
                    }
                }
            };
            if !in_heredoc && !is_blank(&expanded[..cel]) && !history_only(&expanded[..cel]) {
                hist_add(&expanded[..cel]);
            }
            if cmd_len + cel + 1 > MAX_CMD {
                err_puts("sh: command too long\n");
                set_status(1);
                aborted = true;
                break;
            }
            if in_heredoc {
                cmd_buf[cmd_len..cmd_len + cel].copy_from_slice(&buf[..cel]);
            } else {
                cmd_buf[cmd_len..cmd_len + cel].copy_from_slice(&expanded[..cel]);
            }
            cmd_len += cel;
            cmd_buf[cmd_len] = b'\n';
            cmd_len += 1;
        }
        if aborted {
            continue;
        }
        let st = run_compound(&cmd_buf[..cmd_len], &rtoks[..ntoks]);
        set_status(st);
    }
}
