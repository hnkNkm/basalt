//! Shared basename/dirname implementation (dispatched by argv[0]; the two
//! image binaries are separate cargo targets that both include this file).

use core::ffi::c_char;
use ulib::arg;

/// `basename NAME [SUFFIX]` / `dirname NAME`: the final path component (with
/// SUFFIX removed) or the path without it. Trailing slashes collapse;
/// a top-level dirname is `/`, a bare name's dirname is `.`. Usage 2.
pub fn run(argc: usize, argv: *const *const c_char) -> ! {
    let prog = unsafe { arg(argv, 0) }.to_bytes();
    let is_dirname = prog == b"dirname" || prog.ends_with(b"/dirname");
    let want = if is_dirname { 2 } else { 3 };
    if argc < 2 || argc > want {
        let name = if is_dirname { "dirname" } else { "basename" };
        let mut msg = [0u8; 40];
        let n = name.len();
        msg[..n].copy_from_slice(name.as_bytes());
        let rest = b": usage: NAME [SUFFIX]\n";
        msg[n..n + rest.len()].copy_from_slice(rest);
        ulib::write_all(ulib::STDOUT_FILENO, &msg[..n + rest.len()]);
        ulib::exit(2)
    }
    let name = unsafe { arg(argv, 1) }.to_bytes();
    // NAME without trailing slashes (keep a lone `/`).
    let mut end = name.len();
    while end > 1 && name[end - 1] == b'/' {
        end -= 1;
    }
    let name = &name[..end.max(1)];
    if is_dirname {
        let out = match name.iter().rposition(|&b| b == b'/') {
            None => &b"."[..],
            Some(0) => &b"/"[..],
            Some(k) => {
                let mut e = k;
                while e > 1 && name[e - 1] == b'/' {
                    e -= 1;
                }
                &name[..e.max(1)]
            }
        };
        ulib::write_all(ulib::STDOUT_FILENO, out);
        ulib::write_all(ulib::STDOUT_FILENO, b"\n");
        ulib::exit(0)
    }
    let base = match name.iter().rposition(|&b| b == b'/') {
        None => name,
        Some(k) => &name[k + 1..],
    };
    let mut out = base;
    if argc == 3 {
        let suffix = unsafe { arg(argv, 2) }.to_bytes();
        if !suffix.is_empty() && base.len() > suffix.len() && base.ends_with(suffix) {
            out = &base[..base.len() - suffix.len()];
        }
    }
    ulib::write_all(ulib::STDOUT_FILENO, out);
    ulib::write_all(ulib::STDOUT_FILENO, b"\n");
    ulib::exit(0)
}
