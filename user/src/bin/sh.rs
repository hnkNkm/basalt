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
    arg, chdir, close, dup, dup2, exec, exit, getcwd, getdents, getpid, kill_group, open_cstr,
    pipe_flags, puts, read, set_cloexec, setpgid, sig_default, sig_ignore, spawn_flags, stat,
    tcgetpgrp, tcsetpgrp, tcsets, tiocgkana, tiocskana, utf8_unit_len, wait_flags, wifcontinued,
    wifstopped, write, write_all, DirEnt, Line, Stat, Termios, CWD_MAX, KIND_DIR, KIND_FILE,
    MAX_ARGC, O_APPEND, O_CLOEXEC, O_CREAT, O_RDONLY, O_TRUNC, O_WRONLY, SIGCONT, SIGINT, SIGKILL,
    SIGTSTP, SIGTTIN, SIGTTOU, SPAWN_PGID_NEW, SPAWN_PGID_NEW_FG, STDIN_FILENO, STDOUT_FILENO,
    WCONTINUED, WNOHANG, WUNTRACED,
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
/// Longest expanded word.
const WORD_BUF: usize = 256;
/// Most list items (`;`/`&&`/`||`/`&`) on a line.
const MAX_LIST: usize = 16;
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

const HELP: &str = "builtins: exit [code], echo <args...>, clear, help, pid, cd [dir], pwd, exec <cmd> [args...], jobs, fg [N], bg [N], history, kana [on|off|status], true, false, break [N], continue [N], return [N], test EXPR, [ EXPR ]\n\
quotes: '...' literal, \"...\" with $NAME/${NAME}/$?/$0..$9/$#, \\ escapes the next byte (inside double quotes for $, \" and \\)\n\
vars: NAME=value (shell-only, not exported); $NAME/${NAME}/$?/$0..$9/$#; undefined is empty\n\
arith: $((expr)) i64 wrapping + - * / % << >> < <= > >= == != & ^ | && || !; variables decimal, unset 0\n\
lists: cmd1; cmd2, cmd1 && cmd2, cmd1 || cmd2; a trailing & backgrounds the preceding pipeline; $? is the last status\n\
pipeline/redir: cmd1 | cmd2, <, >, >>; builtins/functions cannot be pipeline stages; glob * and ? (one UTF-8 unit) use the mount-aware case rule\n\
control: if ... then ... [elif ... then ...] [else ...] fi; for NAME in ...; do ... done; while/until ...; do ... done; break [N]; continue [N]; return [N]\n\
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
    let _ = tcsets(STDIN_FILENO, &Termios::new());
    puts("\x1b[?25h");
}

/// One shell variable. Values are shell-only: `spawn`/`exec` have no
/// environment block, so children never see them.
#[derive(Clone, Copy)]
struct Var {
    used: bool,
    name_len: u8,
    name: [u8; VAR_NAME_MAX],
    value_len: u16,
    value: [u8; VAR_VALUE_MAX],
}

const NO_VAR: Var = Var {
    used: false,
    name_len: 0,
    name: [0; VAR_NAME_MAX],
    value_len: 0,
    value: [0; VAR_VALUE_MAX],
};

static mut VARS: [Var; VAR_MAX] = [NO_VAR; VAR_MAX];
static mut LAST_STATUS: u64 = 0;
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

/// Read the fixed root `CONFIG.TXT` at startup. The minimal format is one
/// `NAME=value` per line; blank lines and lines starting with `#` are ignored,
/// values are taken literally (no quotes/expansion), and invalid/oversized
/// lines or a missing file are silently ignored. Variables are shell-only.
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
            let mut n = 0u64;
            let mut j = i + 1;
            let mut have = false;
            if j < input.len() && input[j] == b'!' {
                n = hist_total();
                j += 1;
                have = true;
            } else {
                while j < input.len() && input[j].is_ascii_digit() {
                    n = n
                        .saturating_mul(10)
                        .saturating_add((input[j] - b'0') as u64);
                    j += 1;
                    have = true;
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
        if b == b'$' && i + 2 < line.len() && line[i + 1] == b'(' && line[i + 2] == b'(' {
            i = arith_end(line, i)?;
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
        if (word[i] == b'*' || word[i] == b'?') && !mask[i] {
            return true;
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
                        i = expand_dollar(
                            cmd,
                            i,
                            &mut word,
                            &mut mask,
                            &mut wlen,
                            true,
                            &mut started,
                        )?;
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
                i = expand_dollar(cmd, i, &mut word, &mut mask, &mut wlen, false, &mut started)?;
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
    let d = func_depth();
    if d == 0 {
        0
    } else {
        pos_stack()[(d - 1) as usize].argc as usize
    }
}

/// Copy `$0`/`$1`..`$9` into `out` for arithmetic numeric conversion.
fn pos_value_to(idx: usize, out: &mut [u8; POS_ARG_MAX]) -> usize {
    let d = func_depth();
    if idx == 0 {
        if d == 0 {
            let b = b"sh";
            out[..b.len()].copy_from_slice(b);
            return b.len();
        }
        let f = &pos_stack()[(d - 1) as usize];
        let n = f.name_len as usize;
        out[..n].copy_from_slice(&f.name[..n]);
        return n;
    }
    if d > 0 && idx <= POS_MAX {
        let f = &pos_stack()[(d - 1) as usize];
        if idx <= f.n as usize {
            let len = f.lens[idx - 1] as usize;
            out[..len].copy_from_slice(&f.vals[idx - 1][..len]);
            return len;
        }
    }
    0
}

/// Push `$0` (function name or `sh`), `$#`, or `$1`..`$9` (empty if absent).
fn push_positional(
    word: &mut [u8; WORD_BUF],
    mask: &mut [bool; WORD_BUF],
    wlen: &mut usize,
    idx: usize,
    quoted: bool,
) -> Result<(), &'static str> {
    let d = func_depth();
    if idx == 0 {
        if d == 0 {
            for &b in b"sh" {
                word_push(word, mask, wlen, b, quoted)?;
            }
        } else {
            let f = &pos_stack()[(d - 1) as usize];
            let n = f.name_len as usize;
            for k in 0..n {
                word_push(word, mask, wlen, f.name[k], quoted)?;
            }
        }
        return Ok(());
    }
    if d > 0 && idx <= POS_MAX {
        let f = &pos_stack()[(d - 1) as usize];
        if idx <= f.n as usize {
            let len = f.lens[idx - 1] as usize;
            for k in 0..len {
                word_push(word, mask, wlen, f.vals[idx - 1][k], quoted)?;
            }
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

/// Expand `$?`, `$NAME`, `${NAME}` at `cmd[i] == b'$'`; returns the new index.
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
    if j + 1 < cmd.len() && cmd[j] == b'(' && cmd[j + 1] == b'(' {
        *started = true;
        let end = arith_end(cmd, i)?;
        let v = eval_arith(&cmd[j + 2..end - 2])?;
        push_i64(word, mask, wlen, v, quoted)?;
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
    let mut k = 0;
    while k < n {
        word_push(word, mask, wlen, value[k], quoted)?;
        k += 1;
    }
    Ok(j)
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
            if ends[i] == starts[i] {
                return Err("empty redirection target\n");
            }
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
    buf: &[u8; TOK_BUF],
    starts: &[usize; MAX_TOK],
    ends: &[usize; MAX_TOK],
    p: &Pipeline,
) -> Option<(i64, i64)> {
    // SAFETY (both): tokenization wrote a NUL at `ends[i]` and words hold no NUL.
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
            write_all(STDOUT_FILENO, b"sh: test: ");
            puts("missing ']'\n");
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
            write_all(STDOUT_FILENO, b"sh: test: ");
            puts("syntax error\n");
            2
        }
        Err(msg) => {
            write_all(STDOUT_FILENO, b"sh: test: ");
            puts(msg);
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
                puts("sh: exit: numeric argument required\n");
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
        } else {
            let dir = if argc == 2 { argv[1] } else { c"/" };
            if chdir(dir) < 0 {
                report_arg(b"cd", dir.to_bytes(), "not found\n");
                ret = 1;
            }
        }
    } else if cmd == b"exec" {
        if argc < 2 {
            puts("usage: exec <cmd> [args...]\n");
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
        if func_depth() == 0 {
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
        || cmd == b"exec"
        || cmd == b"jobs"
        || cmd == b"fg"
        || cmd == b"bg"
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
            puts("sh: too many arguments (max 16)\n");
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
            puts("sh: empty command\n");
            return 1;
        }
        s += 1;
    }

    let first = argv[0][0].to_bytes();
    let special = is_special_builtin(first);
    let fidx = if special { None } else { find_func(first) };
    let builtin = is_builtin(first);
    let shell_cmd = fidx.is_some() || builtin;
    // Builtins and functions: single stage only, stdout redirection around
    // the call. Special builtins are never overridden by functions.
    s = 0;
    while s < p.stages {
        let c = argv[s][0].to_bytes();
        if p.stages > 1 {
            if !is_special_builtin(c) && find_func(c).is_some() {
                report(c, "function cannot be used in a pipeline\n");
                return 1;
            }
            if is_builtin(c) {
                report(c, "builtin cannot be used in a pipeline\n");
                return 1;
            }
        }
        s += 1;
    }
    // A background pipeline needs a free job slot before anything starts.
    if background && !shell_cmd && jobs().iter().all(|j| j.used) {
        puts("sh: too many jobs\n");
        return 1;
    }
    let Some((infd, outfd)) = open_redirs(buf, starts, ends, p) else {
        return 1;
    };
    if shell_cmd {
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
        let st = if let Some(fi) = fidx {
            run_function(fi, &argv[0][..p.len[0]])
        } else {
            run_builtin(&argv[0][..p.len[0]])
        };
        if saved >= 0 {
            dup2(saved as u64, STDOUT_FILENO); // drops the file: flushed here
            close(saved as u64);
        }
        return st;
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
        return 1;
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
            puts("sh: too many jobs, killing stopped job\n");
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
        write(STDOUT_FILENO, b"sh: ");
        write(STDOUT_FILENO, w);
        Line::new()
            .str(": exited with status ")
            .num(status)
            .str("\n")
            .flush();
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
            if b == b'"' {
                double = false;
            }
            i += 1;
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
            b'\n' | b';' => (RT_SEP, 1usize),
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
            b'<' => (RT_REDIR, 1),
            b'>' => {
                if i + 1 < src.len() && src[i + 1] == b'>' {
                    (RT_REDIR, 2)
                } else {
                    (RT_REDIR, 1)
                }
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
                    if c == b'$' && i + 2 < src.len() && src[i + 1] == b'(' && src[i + 2] == b'(' {
                        i = arith_end(src, i)?;
                        continue;
                    }
                    if c == b'{' && i > start && src[i - 1] == b')' {
                        break;
                    }
                    if c == b' '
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
        _ => None,
    }
}

fn word_is(src: &[u8], tok: RawTok, want: &[u8]) -> bool {
    tok.kind == RT_WORD && &src[tok.start as usize..tok.end as usize] == want
}

fn is_list_op(kind: u8) -> bool {
    matches!(kind, RT_SEP | RT_AND | RT_OR | RT_BG)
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
            RT_SEP | RT_AND | RT_OR | RT_BG | RT_PIPE => cmd_pos = true,
            RT_REDIR => {}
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
                        Kw::Then | Kw::Elif | Kw::Else | Kw::Do => cmd_pos = true,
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
        puts("sh: too deeply nested\n");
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
            puts("sh: function argument too long\n");
            return 1;
        }
        frame.lens[k] = b.len() as u16;
        frame.vals[k][..b.len()].copy_from_slice(b);
        k += 1;
    }
    pos_stack()[depth as usize] = frame;
    set_func_depth(depth + 1);
    let mut rtoks = [NO_RTOK; MAX_RTOK];
    let res = match raw_tokenize(&body[..blen], &mut rtoks) {
        Ok(ntoks) => run_list(&body[..blen], &rtoks[..ntoks], 0, ntoks, &[], 0, true),
        Err(msg) => Err(msg),
    };
    set_func_depth(depth);
    match res {
        Err(msg) => {
            clear_control();
            puts("sh: ");
            puts(msg);
            1
        }
        Ok(r) => {
            if r.stop.is_some() {
                clear_control();
                puts("sh: syntax error\n");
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
    let mut expect_brace = false;
    let mut saw = false;
    let mut cmd_pos = true;
    for &tok in toks {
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
        match tok.kind {
            RT_SEP | RT_AND | RT_OR | RT_BG | RT_PIPE => cmd_pos = true,
            RT_REDIR => {}
            RT_WORD if cmd_pos => match kw_at(src, tok) {
                Some(Kw::If | Kw::For | Kw::While | Kw::Until) => {
                    kw_depth += 1;
                    saw = true;
                    cmd_pos = true;
                }
                Some(Kw::Then | Kw::Elif | Kw::Else | Kw::Do) => {
                    saw = true;
                    cmd_pos = true;
                }
                Some(Kw::Fi | Kw::Done) => {
                    saw = true;
                    kw_depth -= 1;
                    cmd_pos = false;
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
                    } else {
                        cmd_pos = false;
                    }
                }
            },
            _ => {}
        }
    }
    (kw_depth + brace_depth, saw)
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
    loop {
        while i < end && toks[i].kind == RT_SEP {
            i += 1;
        }
        if i >= end {
            return Ok(ListRes {
                st,
                next: i,
                stop: None,
                control: false,
            });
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
                _ => return Err("syntax error\n"),
            };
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
                        || matches!(toks[i].kind, RT_AND | RT_OR | RT_BG)
                    {
                        return Err("syntax error\n");
                    }
                    if let Some(k2) = kw_at(src, toks[i]) {
                        if !matches!(k2, Kw::If | Kw::For | Kw::While | Kw::Until) {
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
                            || matches!(toks[i].kind, RT_AND | RT_OR | RT_BG)
                        {
                            return Err("syntax error\n");
                        }
                        if let Some(k2) = kw_at(src, toks[i]) {
                            if !matches!(k2, Kw::If | Kw::For | Kw::While | Kw::Until) {
                                return Err("syntax error\n");
                            }
                        }
                        run = if kind == RT_AND { st == 0 } else { st != 0 };
                    }
                    _ => return Err("syntax error\n"),
                }
                continue;
            }
            if w == b"{" || w == b"}" {
                return Err("syntax error\n");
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
        if exec && run {
            let bs = toks[start_i].start as usize;
            let be = toks[i - 1].end as usize;
            st = run_command(&src[bs..be], bg);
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
                    || matches!(toks[i].kind, RT_AND | RT_OR | RT_BG)
                {
                    return Err("syntax error\n");
                }
                if let Some(k2) = kw_at(src, toks[i]) {
                    if !matches!(k2, Kw::If | Kw::For | Kw::While | Kw::Until) {
                        return Err("syntax error\n");
                    }
                }
                run = if kind == RT_AND { st == 0 } else { st != 0 };
            }
            _ => return Err("syntax error\n"),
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
            puts("sh: cannot assign variable\n");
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
                puts("sh: syntax error\n");
                1
            } else {
                r.st
            }
        }
        Err(msg) => {
            puts("sh: ");
            puts(msg);
            1
        }
    }
}

/// Tokenize, expand variables/globs and run one list command.
fn run_command(raw: &[u8], background: bool) -> u64 {
    let mut tok_buf = [0u8; TOK_BUF];
    let mut starts = [0usize; MAX_TOK];
    let mut ends = [0usize; MAX_TOK];
    let mut ntok = match tokenize(raw, &mut tok_buf, &mut starts, &mut ends) {
        Ok(n) => n,
        Err(msg) => {
            puts("sh: ");
            puts(msg);
            return 1;
        }
    };
    if ntok == 0 {
        return 0;
    }
    match apply_assignments(&tok_buf, &mut starts, &mut ends, &mut ntok) {
        Some(true) => return status(),
        Some(false) => {}
        None => {
            puts("sh: cannot assign variable\n");
            return 1;
        }
    }
    match parse(&tok_buf, &starts, &ends, ntok) {
        Ok(p) => run_line(&tok_buf, &starts, &ends, &p, background),
        Err(msg) => {
            puts("sh: ");
            puts(msg);
            1
        }
    }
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
    load_config();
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
        let clen = comment_len(&buf[..len]);
        if is_blank(&buf[..clen]) {
            continue;
        }
        let elen = match history_expand(&buf[..clen], &mut expanded) {
            Ok(n) => n,
            Err(msg) => {
                puts("sh: ");
                puts(msg);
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
                puts("sh: ");
                puts(msg);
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
                    puts("sh: ");
                    puts(msg);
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
            puts("sh: command too long\n");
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
                    puts("sh: ");
                    puts(msg);
                    set_status(1);
                    aborted = true;
                    break;
                }
            };
            let (depth, _) = scan_depth(&cmd_buf[..cmd_len], &rtoks[..ntoks]);
            if depth <= 0 {
                break;
            }
            let cont_len = match script.as_mut() {
                Some(sc) => match sc.next_visible_line(&mut buf) {
                    Some(n) => n,
                    None => {
                        puts("sh: syntax error\n");
                        set_status(1);
                        script_done(sc.path);
                        sh_quit(1);
                    }
                },
                None => {
                    puts(">> ");
                    match read_line(&mut buf) {
                        Input::Line(n) => n,
                        Input::Interrupted => {
                            aborted = true;
                            break;
                        }
                        Input::Eof => {
                            puts("sh: syntax error\n");
                            set_status(1);
                            sh_quit(1);
                        }
                    }
                }
            };
            let cclen = comment_len(&buf[..cont_len]);
            if is_blank(&buf[..cclen]) {
                continue;
            }
            let cel = match history_expand(&buf[..cclen], &mut expanded) {
                Ok(n) => n,
                Err(msg) => {
                    puts("sh: ");
                    puts(msg);
                    set_status(1);
                    aborted = true;
                    break;
                }
            };
            if !is_blank(&expanded[..cel]) && !history_only(&expanded[..cel]) {
                hist_add(&expanded[..cel]);
            }
            if cmd_len + cel + 1 > MAX_CMD {
                puts("sh: command too long\n");
                set_status(1);
                aborted = true;
                break;
            }
            cmd_buf[cmd_len..cmd_len + cel].copy_from_slice(&expanded[..cel]);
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
