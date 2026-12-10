//! `winsz`: report the console text size, then exercise the minimal VT subset
//! (CUP, ED, EL, SGR reverse, DECTCEM) by drawing a small box. Serial output:
//! `winsz: <cols>x<rows>` and `winsz: vt ok`; the escape bytes between them
//! are visible in the serial log but are not part of the asserted lines.

#![no_std]
#![no_main]

use ulib::{exit, puts, tiocgwinsz, Line, Winsize};

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let mut ws = Winsize::default();
    if tiocgwinsz(0, &mut ws) != 0 || ws.cols == 0 || ws.rows == 0 {
        puts("winsz: FAIL\n");
        exit(1)
    }
    Line::new()
        .str("winsz: ")
        .num(ws.cols as u64)
        .str("x")
        .num(ws.rows as u64)
        .str("\n")
        .flush();

    // A 3-row box at rows 3-5, columns 5-9.
    puts("\x1b[?25l"); // DECTCEM: hide the cursor while drawing
    puts("\x1b[2J"); // ED 2: clear and home
    puts("\x1b[3;5H+---+"); // CUP
    puts("\x1b[4;5H|   |");
    puts("\x1b[5;5H+---+");
    puts("\x1b[4;7H\x1b[7m \x1b[0m"); // SGR reverse on/off
    puts("\x1b[4;5H\x1b[2K"); // EL 2: whole line
    puts("\x1b[4;5H|   |");
    puts("\x1b[5;10H\x1b[K"); // EL 0: cursor to end of line
    puts("\x1b[6;1H\x1b[J"); // ED 0: cursor to end of screen
    puts("\x1b[?25h"); // DECTCEM: show the cursor

    // CR LF keeps the final status line clean in the serial log regardless of
    // where on the framebuffer the box left the cursor.
    puts("\x1b[7;1H\r\nwinsz: vt ok\n");
    exit(0)
}
