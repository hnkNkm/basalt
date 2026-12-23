//! The CUI shell: prompt, line editing, built-in commands.

use crate::irq::hlt;
use crate::keyboard;
use crate::print;
use alloc::string::String;
use common::utf8_decode;

/// The kernel version string (the `version` builtin and `/proc/version`).
pub(crate) const VERSION: &str = "os 0.1.0 (x86_64, hobby kernel)";

/// Init program started before the first kernel prompt (the user-space shell).
const INIT_PATH: &str = "sh.elf";

/// Start `INIT_PATH` through the same path as `run` (ppid 0, argv = [path])
/// and return when it and everything it spawned is gone. A missing file or
/// filesystem only prints one line: the kernel shell below is the fallback.
fn start_init() {
    if !crate::vfs::has_root() {
        print!("[os] init: no filesystem, using the kernel shell\n");
        return;
    }
    match crate::vfs::lookup(INIT_PATH) {
        Some((_, false)) => {
            print!("[os] init: starting {}\n", INIT_PATH);
            crate::process::run(&[INIT_PATH]);
        }
        _ => print!(
            "[os] init: {} not found, using the kernel shell\n",
            INIT_PATH
        ),
    }
}

pub fn run() -> ! {
    start_init();
    print!("{} ready. Type 'help' for commands.\n", VERSION);
    loop {
        print!("> ");
        let mut line = String::new();
        loop {
            match keyboard::pop() {
                Some(0x08) => {
                    if line.pop().is_some() {
                        print!("\x08");
                    }
                }
                Some(keyboard::CTRL_C) => {
                    // Ctrl-C at the prompt: drop the line and re-prompt.
                    print!("^C\n");
                    break;
                }
                Some(b'\n') => {
                    print!("\n");
                    exec(&line);
                    break;
                }
                Some(c) if c == b' ' || c.is_ascii_graphic() => {
                    if line.len() < 128 {
                        line.push(c as char);
                        print!("{}", c as char);
                    }
                }
                Some(_) => {}
                None => hlt(),
            }
        }
    }
}

#[inline(never)]
fn exec(line: &str) {
    let mut parts = line.split_whitespace();
    let cmd = match parts.next() {
        Some(c) => c,
        None => return,
    };
    let args: alloc::vec::Vec<&str> = parts.collect();
    match cmd {
        "help" => print!(
            "commands: help, echo <text...>, clear, uptime, date, sleep <ms>, ls [path], cat <file>, run <file> [<file>...], meminfo, irqs, version, reboot, poweroff\n"
        ),
        "echo" => {
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    print!(" ");
                }
                print!("{}", a);
            }
            print!("\n");
        }
        "clear" => crate::console::clear(),
        "uptime" => {
            let (s, cs) = crate::timer::uptime_secs();
            print!("up {}.{:02} s\n", s, cs);
        }
        "date" => {
            let (y, mo, d, h, mi, s) = crate::rtc::now();
            print!("date: {:04}-{:02}-{:02} {:02}:{:02}:{:02}\n", y, mo, d, h, mi, s);
        }
        "sleep" => match args.first().and_then(|s| s.parse::<u64>().ok()) {
            Some(ms) if ms <= 10_000 => {
                crate::timer::sleep_ms(ms);
            }
            Some(_) => print!("sleep: max 10000 ms\n"),
            None => print!("usage: sleep <ms>\n"),
        },
        "ls" => {
            let path = args.first().copied().unwrap_or("/");
            match crate::vfs::list(path) {
                Some(items) if items.is_empty() => print!("(empty)\n"),
                Some(items) => {
                    for (name, size, is_dir) in items {
                        if is_dir {
                            print!("{:<12} <DIR>\n", name);
                        } else {
                            print!("{:<12} {}\n", name, size);
                        }
                    }
                }
                None => print!("ls: cannot read directory '{}'\n", path),
            }
        }
        "cat" => match args.first() {
            None => print!("usage: cat <file>\n"),
            Some(path) => match crate::vfs::open(path, crate::vfs::OpenMode::Read) {
                Ok(mut file) => {
                    cat_stream(&mut file);
                    let _ = file.close();
                }
                Err(_) => print!("cat: no such file: '{}'\n", path),
            },
        },
        "crash" => match args.first().copied() {
            Some("panic") => panic!("shell: crash panic"),
            Some("fault") => unsafe {
                // Ring 0 cannot otherwise reach an unmapped kernel address:
                // this is the deliberate exception-path test trigger.
                let addr = 0xffff_ffff_0000_0000u64;
                core::arch::asm!("mov rax, [{addr}]", addr = in(reg) addr, out("rax") _, options(nostack));
            },
            _ => print!("usage: crash panic|fault\n"),
        },
        "run" => {
            if args.is_empty() {
                print!("usage: run <file>\n");
            } else {
                crate::process::run(&args);
            }
        }
        "meminfo" => meminfo(),
        "irqs" => {
            use core::sync::atomic::Ordering::Relaxed;
            print!(
                "irqs: timer {}, keyboard {}, serial {}, ahci {}, spurious {}, unknown {}\n",
                crate::irq::TIMER_COUNT.load(Relaxed),
                crate::irq::KEYBOARD_COUNT.load(Relaxed),
                crate::irq::SERIAL_COUNT.load(Relaxed),
                crate::irq::AHCI_COUNT.load(Relaxed),
                crate::irq::SPURIOUS_COUNT.load(Relaxed),
                crate::irq::UNKNOWN_COUNT.load(Relaxed)
            );
        }
        "version" => print!("{}\n", VERSION),
        "poweroff" => match crate::syscall::sync_and_poweroff() {
            Ok(()) => {}
            Err(reason) => print!("poweroff: {}\n", reason),
        },
        "reboot" => {
            print!("rebooting...\n");
            crate::port::Port(0x64).outb(0xfe);
            loop {
                hlt();
            }
        }
        other => print!("unknown command: '{}'\n", other),
    }
}

fn meminfo() {
    let (free, used, total) = crate::frames::stats();
    let (hused, hfree) = crate::heap::stats();
    print!(
        "frames: total {} ({} MiB), free {}, used {}\n",
        total,
        total / 256,
        free,
        used
    );
    print!("heap:   used {} B, free {} B\n", hused, hfree);
}

/// Binary data: print the total length + the first bytes as hex.
fn hex_preview(first: &[u8], total: u64) {
    print!("(binary, {} bytes):", total);
    for b in first.iter().take(16) {
        print!(" {:02x}", b);
    }
    if total > 16 {
        print!(" ...");
    }
    print!("\n");
}

/// True when the trailing bytes are a valid but incomplete UTF-8 sequence
/// (a lead byte with fewer continuation bytes than it needs).
fn incomplete_utf8(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let need = match bytes[0] {
        0xC2..=0xDF => 2usize,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return false,
    };
    if bytes.len() >= need {
        return false;
    }
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] & 0xC0 != 0x80 {
            return false;
        }
        i += 1;
    }
    true
}

/// Text: printable ASCII plus newline, carriage return and tab, and valid
/// UTF-8 multibyte scalars (a final incomplete scalar is tolerated; the
/// streaming printer carries it into the next chunk).
fn is_text(chunk: &[u8]) -> bool {
    let mut i = 0;
    while i < chunk.len() {
        let b = chunk[i];
        if b < 0x80 {
            if !(b == b'\n' || b == b'\r' || b == b'\t' || (0x20..0x7f).contains(&b)) {
                return false;
            }
            i += 1;
        } else {
            match utf8_decode(&chunk[i..]) {
                Some((cp, n)) => {
                    if (0x80..=0x9F).contains(&cp) {
                        return false;
                    }
                    i += n;
                }
                None if incomplete_utf8(&chunk[i..]) => return true,
                None => return false,
            }
        }
    }
    true
}

/// `cat` without a whole-file buffer: the file is read in 4 KiB chunks. The
/// first chunk decides text or binary (a binary file prints only the hex
/// preview of its first bytes and its true size); UTF-8 text is passed
/// through byte-exactly (a scalar split across chunk boundaries is carried
/// over), while later malformed/control bytes of a text-looking file are
/// printed as `?`.
fn cat_stream(file: &mut crate::vfs::VfsFile) {
    let total = file.size();
    let mut buf = [0u8; 4096];
    let mut off = 0u64;
    let mut first = true;
    let mut carry = [0u8; 4];
    let mut carry_len = 0usize;
    loop {
        let n = match file.read_at(off, &mut buf) {
            Ok(n) => n,
            Err(_) => {
                print!("cat: read error\n");
                return;
            }
        };
        if n == 0 {
            break;
        }
        if first {
            first = false;
            if !is_text(&buf[..n]) {
                hex_preview(&buf[..n], total);
                return;
            }
        }
        let mut work = [0u8; 4096 + 4];
        work[..carry_len].copy_from_slice(&carry[..carry_len]);
        work[carry_len..carry_len + n].copy_from_slice(&buf[..n]);
        let total_len = carry_len + n;
        carry_len = 0;
        let mut out = [0u8; 4096 + 4];
        let mut out_len = 0usize;
        let mut i = 0usize;
        while i < total_len {
            let b = work[i];
            if b < 0x80 {
                let ok = b == b'\n' || b == b'\r' || b == b'\t' || (0x20..0x7f).contains(&b);
                out[out_len] = if ok { b } else { b'?' };
                out_len += 1;
                i += 1;
            } else {
                match utf8_decode(&work[i..total_len]) {
                    Some((cp, len)) => {
                        if (0x80..=0x9F).contains(&cp) {
                            for _ in 0..len {
                                out[out_len] = b'?';
                                out_len += 1;
                            }
                        } else {
                            out[out_len..out_len + len].copy_from_slice(&work[i..i + len]);
                            out_len += len;
                        }
                        i += len;
                    }
                    None => {
                        let rem = &work[i..total_len];
                        if incomplete_utf8(rem) {
                            carry_len = rem.len();
                            carry[..carry_len].copy_from_slice(rem);
                            break;
                        }
                        out[out_len] = b'?';
                        out_len += 1;
                        i += 1;
                    }
                }
            }
        }
        if out_len > 0 {
            if let Ok(s) = core::str::from_utf8(&out[..out_len]) {
                print!("{}", s);
            }
        }
        off += n as u64;
    }
    while carry_len > 0 {
        print!("?");
        carry_len -= 1;
    }
}
