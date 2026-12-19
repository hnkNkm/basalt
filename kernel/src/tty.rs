//! The console tty ledger: attributes, line editor, foreground group and
//! Ctrl-Z policy.
//!
//! There is ONE console; sessions use `setsid`/`Process.ctty` to attach their
//! controlling terminal. Its state lives in `Sched.tty` and is touched only
//! under the BKL, like the scheduler slots.
//! Keeping it as a field (rather than a second static) lets the existing
//! `&mut Sched` call paths read and update it without a second borrow; this
//! module owns the type and its methods.
//!
//! The console default is cooked `Termios::new()` (`ISIG|ICANON|ECHO|ECHOE`
//! with the standard erase/kill/EOF characters). The editor is entered when
//! `ICANON` is set; otherwise the fd layer keeps the byte-oriented path and
//! echoes raw bytes when `ECHO` is set. Echo is generated only from the
//! `read` context, never from the IRQ path. `Termios::raw()` is available for
//! programs that want the old byte-oriented behavior. Raw `VMIN`/`VTIME` are
//! handled by `fd::read_raw` (minimum-byte and first-byte-or-timeout modes).
//!
//! `fg_pgrp` is a pid (0 = no foreground group). A group with no alive member
//! may remain named until the next `tty_setpgrp`, but `stdin_gate` never
//! grants it input. `job_control` false is the kernel `run` batch: Ctrl-Z is
//! dropped because the `>` shell cannot continue a stopped job.
//!
//! `batch_active` stays in `Sched`: it gates the kernel-shell `run` batch,
//! not the terminal, and callers pass it explicitly.

use common::{Termios, Winsize, ICANON};
use kcore::tty::{Editor, Event};

/// Which terminal a tty handle or a process's controlling terminal names.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TtyKind {
    /// The one physical console tty (`Sched.tty`).
    Console,
    /// The slave side of one pseudo-terminal pair (`pty` index 0 or 1).
    Pty(u8),
}

/// Terminal state shared by the console and the pty slave: attributes, line
/// editor, foreground group, session owner, raw timeout deadline and text
/// size. No allocation (IRQ paths read the policy fields).
pub struct Tty {
    fg_pgrp: u64,
    job_control: bool,
    termios: Termios,
    editor: Editor,
    /// Deadline (timer ticks) of a raw `VMIN=0, VTIME>0` read; 0 = none.
    raw_deadline: u64,
    /// Session id that owns this terminal as its controlling terminal (0 =
    /// none).
    owner_sid: u64,
    /// Text grid for `TIOCGWINSZ` on a pty; the console reports its own
    /// framebuffer grid and ignores this field.
    winsize: Winsize,
}

/// Default pty text size: the same 80x24 fallback the full-screen apps use.
const DEFAULT_ROWS: u16 = 24;
const DEFAULT_COLS: u16 = 80;

impl Tty {
    pub const fn new() -> Self {
        Tty {
            fg_pgrp: 0,
            job_control: true,
            termios: Termios::new(),
            editor: Editor::new(),
            raw_deadline: 0,
            owner_sid: 0,
            winsize: Winsize {
                rows: DEFAULT_ROWS,
                cols: DEFAULT_COLS,
                xpixel: 0,
                ypixel: 0,
            },
        }
    }

    /// The console foreground process group (0 = none).
    pub fn fg_pgrp(&self) -> u64 {
        self.fg_pgrp
    }

    /// Whether Ctrl-Z is honoured for the foreground group (false for a
    /// `run` batch).
    pub fn job_control(&self) -> bool {
        self.job_control
    }

    /// Make `pgid` the console foreground group and record the Ctrl-Z policy.
    /// The caller has already checked that a non-zero group has an alive
    /// member.
    pub fn set_foreground(&mut self, pgid: u64, job_control: bool) {
        self.fg_pgrp = pgid;
        self.job_control = job_control;
    }

    /// End of a batch: no foreground group, Ctrl-Z enabled for the next one,
    /// and the cooked default attributes with an empty editor.
    pub fn reset(&mut self) {
        self.set_foreground(0, true);
        self.termios = Termios::new();
        self.editor.clear();
        self.raw_deadline = 0;
        self.owner_sid = 0;
        self.winsize = Winsize {
            rows: DEFAULT_ROWS,
            cols: DEFAULT_COLS,
            xpixel: 0,
            ypixel: 0,
        };
    }

    /// The current attributes (a plain copy; `Termios` has no pointers).
    pub fn termios(&self) -> Termios {
        self.termios
    }

    /// Apply an already validated attribute block. A pending/ready line is
    /// discarded: changing the discipline must not leak an old line into the
    /// new mode.
    pub fn set_termios(&mut self, t: Termios) {
        self.termios = t;
        self.editor.clear();
        self.raw_deadline = 0;
    }

    /// Deadline of the pending raw timed read (0 = none). The read stores it
    /// once so a syscall restart after a wake does not extend the wait.
    pub fn raw_deadline(&self) -> u64 {
        self.raw_deadline
    }

    pub fn set_raw_deadline(&mut self, until_tick: u64) {
        self.raw_deadline = until_tick;
    }

    pub fn clear_raw_deadline(&mut self) {
        self.raw_deadline = 0;
    }

    /// Session id owning the console as a controlling terminal (0 = none).
    pub fn owner_sid(&self) -> u64 {
        self.owner_sid
    }

    pub fn set_owner_sid(&mut self, sid: u64) {
        self.owner_sid = sid;
    }

    /// Discard a partial/ready line (a claimed Ctrl-C/Ctrl-Z or a mode
    /// change). Does not touch the queued bytes.
    pub fn clear_editor(&mut self) {
        self.editor.clear();
    }

    pub fn canonical(&self) -> bool {
        self.termios.lflag & ICANON != 0
    }

    /// Text grid reported by `TIOCGWINSZ` on the pty slave.
    pub fn winsize(&self) -> Winsize {
        self.winsize
    }

    /// True when the canonical editor holds a complete line (including a
    /// zero-length VEOF line).
    pub fn editor_ready(&self) -> bool {
        self.editor.is_ready()
    }

    /// Move up to `dst.len()` bytes out of a ready canonical line.
    pub fn take_line(&mut self, dst: &mut [u8]) -> usize {
        self.editor.take(dst)
    }

    /// Feed one input byte through the canonical/raw line editor and return
    /// the echo/event for the caller to route to its own output sink.
    pub fn feed(&mut self, b: u8) -> kcore::tty::Feed {
        self.editor.set_kana(crate::keyboard::kana_mode());
        self.editor.feed(&self.termios, b)
    }

    /// Feed queued console bytes through the editor. `Some(n)` is a completed
    /// read (including `n = 0` at VEOF); `None` means no complete line yet and
    /// the caller must block as `Wait::Stdin` and re-execute. Called only
    /// when `canonical()`; echo goes through the console byte sink.
    pub fn read(&mut self, dst: &mut [u8]) -> Option<usize> {
        if dst.is_empty() {
            return Some(0);
        }
        if self.editor.is_ready() {
            return Some(self.editor.take(dst));
        }
        loop {
            let b = crate::keyboard::pop()?;
            let f = self.feed(b);
            if f.echo_len > 0 {
                crate::fd::print_bytes(&f.echo[..f.echo_len]);
            }
            match f.event {
                Event::Line => return Some(self.editor.take(dst)),
                Event::Eof => {
                    self.editor.clear();
                    return Some(0);
                }
                Event::Interrupt => {
                    self.editor.clear();
                    dst[0] = crate::keyboard::CTRL_C;
                    return Some(1);
                }
                Event::Byte(b) => {
                    // Defensive: `read` is called only in canonical mode.
                    dst[0] = b;
                    return Some(1);
                }
                Event::None | Event::Dropped => {}
            }
        }
    }
}
