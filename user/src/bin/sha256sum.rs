//! `sha256sum [FILE...]`: the SHA-256 checksum of each file or stdin, using
//! the `tls` crate's streaming implementation (`tls::sha256::Sha256`,
//! already a path dependency of `user`). Output `<hex>␣␣<name>` (stdin's
//! name is `-`). Missing file `sha256sum: <f>: not found` exit 1, usage 2,
//! `-c` not implemented (documented limit). The rlib is function-GC'd, so
//! only this binary (and the TLS client) carries the compressor.

#![no_std]
#![no_main]

use core::ffi::c_char;
use tls::sha256::Sha256;
use ulib::{
    arg, close, exit, open_cstr, puts, read, report, stat, write_all, Stat, KIND_DIR, O_RDONLY,
    STDIN_FILENO, STDOUT_FILENO,
};

fn hash_stream(fd: u64, name: &[u8]) -> bool {
    let mut h = Sha256::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = read(fd, &mut buf);
        if n < 0 {
            return false;
        }
        if n == 0 {
            break;
        }
        h.update(&buf[..n as usize]);
    }
    let digest = h.finalize();
    let mut hex = [0u8; 64];
    let mut i = 0usize;
    while i < 32 {
        hex[i * 2] = b"0123456789abcdef"[(digest[i] >> 4) as usize];
        hex[i * 2 + 1] = b"0123456789abcdef"[(digest[i] & 0xf) as usize];
        i += 1;
    }
    // `<hex>  <name>\n` (two blanks) in one write.
    let mut out = [0u8; 352];
    out[..64].copy_from_slice(&hex);
    let mut len = 64usize;
    out[len] = b' ';
    out[len + 1] = b' ';
    len += 2;
    let nl = name.len().min(out.len() - len - 1);
    out[len..len + nl].copy_from_slice(&name[..nl]);
    len += nl;
    out[len] = b'\n';
    len += 1;
    write_all(STDOUT_FILENO, &out[..len])
}

fn usage() -> ! {
    puts("usage: sha256sum [file...]\n");
    exit(2)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc > 17 {
        usage();
    }
    if argc == 1 {
        // stdin mode needs an explicit `-` (an implicit read would block on
        // the tty when a script forgets the argument).
        usage();
    }
    let mut ok = true;
    let mut i = 1usize;
    while i < argc {
        let name = unsafe { arg(argv, i) };
        if name.to_bytes() == b"-" {
            if !hash_stream(STDIN_FILENO, b"-") {
                puts("sha256sum: read error\n");
                ok = false;
            }
            i += 1;
            continue;
        }
        let mut st = Stat { size: 0, kind: 0 };
        if stat(name, &mut st) < 0 {
            report("sha256sum", name, "not found");
            ok = false;
            i += 1;
            continue;
        }
        if st.kind == KIND_DIR as u64 {
            report("sha256sum", name, "is a directory");
            ok = false;
            i += 1;
            continue;
        }
        let fd = open_cstr(name, O_RDONLY);
        if fd < 0 {
            report("sha256sum", name, "cannot open");
            ok = false;
            i += 1;
            continue;
        }
        if !hash_stream(fd as u64, name.to_bytes()) {
            report("sha256sum", name, "read error");
            ok = false;
        }
        close(fd as u64);
        i += 1;
    }
    exit(if ok { 0 } else { 1 })
}
