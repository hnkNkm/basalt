//! `print!`/`println!` mirroring output to serial and the framebuffer console.

use core::fmt;

/// Dual sink: everything printed goes to COM1 and the console.
struct Dual;

impl fmt::Write for Dual {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        crate::serial::write_str(s);
        crate::console::write_str(s);
        Ok(())
    }
}

pub fn print_args(args: fmt::Arguments) {
    let _ = fmt::write(&mut Dual, args);
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {
        $crate::print::print_args(format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! println {
    () => {
        $crate::print!("\n")
    };
    ($($arg:tt)*) => {
        $crate::print!("{}\n", format_args!($($arg)*))
    };
}
