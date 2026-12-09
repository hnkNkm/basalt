//! The console tty ledger: the foreground process group and Ctrl-Z policy.
//!
//! There is ONE console tty (one session namespace, one input ring). Its
//! state lives in `Sched.tty` and is touched only under the BKL, like the
//! scheduler slots. Keeping it as a field (rather than a second static) lets
//! the existing `&mut Sched` call paths read and update it without a second
//! borrow; this module owns the type and its methods.
//!
//! Later P7 steps add termios, the canonical line editor and the VMIN/VTIME
//! deadline here; this module already owns the foreground group so
//! `process.rs` does not grow a second copy of the tty state.
//!
//! `fg_pgrp` is a pid (0 = no foreground group). A group with no alive member
//! may remain named until the next `tty_setpgrp`, but `stdin_gate` never
//! grants it input. `job_control` false is the kernel `run` batch: Ctrl-Z is
//! dropped because the `>` shell cannot continue a stopped job.
//!
//! `batch_active` stays in `Sched`: it gates the kernel-shell `run` batch,
//! not the terminal, and callers pass it explicitly.

/// Console tty state. Plain `Copy` data and no allocation (IRQ paths read it).
#[derive(Clone, Copy)]
pub struct Tty {
    fg_pgrp: u64,
    job_control: bool,
}

impl Tty {
    pub const fn new() -> Self {
        Tty {
            fg_pgrp: 0,
            job_control: true,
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

    /// End of a batch: no foreground group, Ctrl-Z enabled for the next one.
    pub fn reset(&mut self) {
        self.set_foreground(0, true);
    }
}
