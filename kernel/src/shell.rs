//! The CUI shell: prompt, line editing, built-in commands.

use alloc::string::String;
use crate::irq::hlt;
use crate::keyboard;
use crate::print;

const VERSION: &str = "os 0.1.0 (x86_64, hobby kernel)";

/// Init program started before the first kernel prompt (the user-space shell).
const INIT_PATH: &str = "sh.elf";

/// Start `INIT_PATH` through the same path as `run` (ppid 0, argv = [path])
/// and return when it and everything it spawned is gone. A missing file or
/// filesystem only prints one line: the kernel shell below is the fallback.
fn start_init() {
    if !crate::ahci::present() || !crate::fat::mounted() {
        print!("[os] init: no filesystem, using the kernel shell\n");
        return;
    }
    match crate::fat::stat(INIT_PATH) {
        Some((_, false)) => {
            print!("[os] init: starting {}\n", INIT_PATH);
            crate::process::run(&[INIT_PATH]);
        }
        _ => print!("[os] init: {} not found, using the kernel shell\n", INIT_PATH),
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

fn exec(line: &str) {
    let mut parts = line.split_whitespace();
    let cmd = match parts.next() {
        Some(c) => c,
        None => return,
    };
    let args: alloc::vec::Vec<&str> = parts.collect();
    match cmd {
        "help" => print!(
            "commands: help, echo <text...>, clear, uptime, date, sleep <ms>, ls [path], cat <file>, run <file> [<file>...], meminfo, irqs, version, reboot\n"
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
            if !crate::ahci::present() {
                print!("ahci: no disk\n");
            } else if !crate::fat::mounted() {
                print!("fat: not mounted\n");
            } else {
                match crate::fat::list(path) {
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
        }
        "cat" => match args.first() {
            None => print!("usage: cat <file>\n"),
            Some(path) => {
                if !crate::ahci::present() {
                    print!("ahci: no disk\n");
                } else if !crate::fat::mounted() {
                    print!("fat: not mounted\n");
                } else {
                    match crate::fat::read_file(path) {
                        Some(data) if data.is_ascii() => {
                            match core::str::from_utf8(&data) {
                                Ok(s) => print!("{}", s),
                                Err(_) => hex_preview(&data),
                            }
                        }
                        Some(data) => hex_preview(&data),
                        None => print!("cat: no such file: '{}'\n", path),
                    }
                }
            }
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
                "irqs: timer {}, keyboard {}, ahci {}, spurious {}, unknown {}\n",
                crate::irq::TIMER_COUNT.load(Relaxed),
                crate::irq::KEYBOARD_COUNT.load(Relaxed),
                crate::irq::AHCI_COUNT.load(Relaxed),
                crate::irq::SPURIOUS_COUNT.load(Relaxed),
                crate::irq::UNKNOWN_COUNT.load(Relaxed)
            );
        }
        "version" => print!("{}\n", VERSION),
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
    print!(
        "heap:   used {} B, free {} B\n",
        hused, hfree
    );
}

/// Non-UTF8 or binary data: print length + first bytes as hex.
fn hex_preview(data: &[u8]) {
    print!("(binary, {} bytes):", data.len());
    for b in data.iter().take(16) {
        print!(" {:02x}", b);
    }
    if data.len() > 16 {
        print!(" ...");
    }
    print!("\n");
}
