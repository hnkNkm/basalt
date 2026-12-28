//! `expr ARG...`: evaluate an arithmetic expression with the shared shell
//! engine (`user/src/arith.rs`, the same operators, precedence and wrapping
//! i64 semantics as `$((...))`). Arguments are joined with blanks first
//! (so `expr 1 + 2` and `expr '1 + 2'` both work). A bare NAME is an error
//! (`expr: undefined variable`, exit 1); `expr` has no variables of its
//! own. Result 0 exits 1 (the POSIX expr convention), anything else exits
//! 0; a syntax/division error exits 1; usage 2.

#![no_std]
#![no_main]

use core::ffi::c_char;
#[path = "../arith.rs"]
mod arith;

use arith::{eval_with, ArithCtx};
use ulib::{arg, exit, puts};

/// `expr` resolves no variables: a bare name is an error.
struct ExprCtx;

impl ArithCtx for ExprCtx {
    const NAME_MAX: usize = 32;

    fn var(&mut self, _name: &[u8]) -> Result<Option<i64>, &'static str> {
        Err("arithmetic: invalid variable value\n")
    }
}

fn usage() -> ! {
    ulib::puts("usage: expr EXPRESSION\n");
    exit(2)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc < 2 {
        usage();
    }
    // Join the arguments with single blanks (bounded).
    let mut buf = [0u8; 512];
    let mut len = 0usize;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        if i > 1 {
            if len + 1 >= buf.len() {
                puts("expr: too long\n");
                exit(1)
            }
            buf[len] = b' ';
            len += 1;
        }
        if len + a.len() > buf.len() {
            puts("expr: too long\n");
            exit(1)
        }
        buf[len..len + a.len()].copy_from_slice(a);
        len += a.len();
        i += 1;
    }
    match eval_with(&buf[..len], ExprCtx) {
        Ok(v) => {
            // Signed decimal in one write.
            let mut digits = [0u8; 20];
            let (neg, mag) = if v < 0 {
                (true, v.wrapping_neg() as u64)
            } else {
                (false, v as u64)
            };
            let mut k = digits.len();
            let mut m = mag;
            loop {
                k -= 1;
                digits[k] = b'0' + (m % 10) as u8;
                m /= 10;
                if m == 0 {
                    break;
                }
            }
            let mut out = [0u8; 24];
            let mut n = 0usize;
            if neg {
                out[0] = b'-';
                n = 1;
            }
            let dl = digits.len() - k;
            out[n..n + dl].copy_from_slice(&digits[k..]);
            n += dl;
            out[n] = b'\n';
            n += 1;
            let _ = ulib::write_all(ulib::STDOUT_FILENO, &out[..n]);
            exit(if v == 0 { 1 } else { 0 })
        }
        Err(msg) => {
            // The error strings end with '\n'.
            puts("expr: ");
            ulib::write_all(ulib::STDOUT_FILENO, msg.as_bytes());
            exit(1)
        }
    }
}
