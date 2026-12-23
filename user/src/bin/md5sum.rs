//! `md5sum [FILE...]`: the MD5 checksum (RFC 1321) of each file or stdin.
//! Output `<hex>␣␣<name>` (two blanks before the name, the GNU convention;
//! stdin's name is `-`). Streaming through a 4 KiB buffer with fixed state
//! (no heap). Host vectors are known test values (`md5("")` =
//! d41d8cd98f00b204e9800998ecf8427e, `md5("abc")` =
//! 900150983cd24fb0d6963f7d28e17f72). Missing file: `md5sum: <f>: not
//! found` exit 1; usage 2; `-c` check mode is not implemented (documented
//! limit).

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{
    arg, close, exit, open_cstr, puts, read, report, stat, write_all, Stat, KIND_DIR, O_RDONLY,
    STDIN_FILENO, STDOUT_FILENO,
};

/// MD5 streaming state.
struct Md5 {
    h: [u32; 4],
    buf: [u8; 64],
    buf_len: usize,
    len_bits: u64,
}

const S: [[u32; 4]; 4] = [
    [7, 12, 17, 22],
    [5, 9, 14, 20],
    [4, 11, 16, 23],
    [6, 10, 15, 21],
];

const K: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

impl Md5 {
    fn new() -> Md5 {
        Md5 {
            h: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476],
            buf: [0; 64],
            buf_len: 0,
            len_bits: 0,
        }
    }

    fn block(&mut self, block: &[u8]) {
        let mut m = [0u32; 16];
        let mut i = 0usize;
        while i < 16 {
            let o = i * 4;
            m[i] = u32::from_le_bytes([block[o], block[o + 1], block[o + 2], block[o + 3]]);
            i += 1;
        }
        let [mut a, mut b, mut c, mut d] = self.h;
        let mut j = 0usize;
        while j < 64 {
            let (f, g) = match j / 16 {
                0 => ((b & c) | (!b & d), j),
                1 => ((d & b) | (!d & c), (5 * j + 1) % 16),
                2 => (b ^ c ^ d, (3 * j + 5) % 16),
                _ => (c ^ (b | !d), (7 * j) % 16),
            };
            let tmp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[j]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[j / 16][j % 4]));
            a = tmp;
            j += 1;
        }
        self.h[0] = self.h[0].wrapping_add(a);
        self.h[1] = self.h[1].wrapping_add(b);
        self.h[2] = self.h[2].wrapping_add(c);
        self.h[3] = self.h[3].wrapping_add(d);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.len_bits = self.len_bits.wrapping_add((data.len() as u64) * 8);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = need.min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.block(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let (blk, rest) = data.split_at(64);
            self.block(blk);
            data = rest;
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finish(mut self, out: &mut [u8; 32]) {
        // The message length in bits (BEFORE the padding).
        let bits = self.len_bits;
        let pad_len = if self.buf_len < 56 {
            56 - self.buf_len
        } else {
            120 - self.buf_len
        };
        let mut pad = [0u8; 72];
        pad[0] = 0x80;
        pad[pad_len..pad_len + 8].copy_from_slice(&bits.to_le_bytes());
        // pad_len + 8 <= 72; the padding is not part of the message length.
        self.update_nolen(&pad[..pad_len + 8]);
        let mut i = 0usize;
        while i < 4 {
            let b = self.h[i].to_le_bytes();
            let mut k = 0usize;
            while k < 4 {
                out[i * 8 + k * 2] = b"0123456789abcdef"[(b[k] >> 4) as usize];
                out[i * 8 + k * 2 + 1] = b"0123456789abcdef"[(b[k] & 0xf) as usize];
                k += 1;
            }
            i += 1;
        }
    }

    /// `update` without counting the length twice (the padding bytes are not
    /// part of the message length).
    fn update_nolen(&mut self, mut data: &[u8]) {
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = need.min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.block(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let (blk, rest) = data.split_at(64);
            self.block(blk);
            data = rest;
        }
        let _ = data; // the padding always completes to a multiple of 64
    }
}

fn hash_stream(fd: u64, name: &[u8]) -> bool {
    let mut md5 = Md5::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = read(fd, &mut buf);
        if n < 0 {
            return false;
        }
        if n == 0 {
            break;
        }
        md5.update(&buf[..n as usize]);
    }
    let mut hex = [0u8; 32];
    md5.finish(&mut hex);
    // `<hex>  <name>\n` (two blanks) in one write.
    let mut out = [0u8; 320];
    out[..32].copy_from_slice(&hex);
    let mut len = 32usize;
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
    puts("usage: md5sum [file...]\n");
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
                puts("md5sum: read error\n");
                ok = false;
            }
            i += 1;
            continue;
        }
        let mut st = Stat { size: 0, kind: 0 };
        if stat(name, &mut st) < 0 {
            report("md5sum", name, "not found");
            ok = false;
            i += 1;
            continue;
        }
        if st.kind == KIND_DIR as u64 {
            report("md5sum", name, "is a directory");
            ok = false;
            i += 1;
            continue;
        }
        let fd = open_cstr(name, O_RDONLY);
        if fd < 0 {
            report("md5sum", name, "cannot open");
            ok = false;
            i += 1;
            continue;
        }
        if !hash_stream(fd as u64, name.to_bytes()) {
            report("md5sum", name, "read error");
            ok = false;
        }
        close(fd as u64);
        i += 1;
    }
    exit(if ok { 0 } else { 1 })
}
