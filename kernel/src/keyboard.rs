//! Keyboard input: PS/2 scancode set 1 (US layout, shift handling, optional
//! kana-only romaji IME) and the COM1 serial receiver, feeding one lock-free
//! ring (IRQ pushes, shell polls). IRQ1 and IRQ4 both target the boot CPU and
//! run with IF=0 under the BKL, so their `push` calls never interleave.

use crate::port::Port;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

const KBD_DATA: Port = Port(0x60);
const KBD_STATUS: Port = Port(0x64);

/// Ring capacity. A serial command line is at most 130 bytes (the shells cap
/// a line at 128); the test driver keeps at most one line in flight, so the
/// producer cannot overrun this.
const RING_SIZE: usize = 256;
const RING_MASK: usize = RING_SIZE - 1;

static RING: Ring = Ring::new();

struct Ring {
    buf: core::cell::UnsafeCell<[u8; RING_SIZE]>,
    head: AtomicUsize, // written by the IRQ handlers
    tail: AtomicUsize, // written by the consumer
}

// Producers are the IRQ1 and IRQ4 handlers (both on the boot CPU, IF=0, under
// the BKL); the consumer is the shell or a `read(0)` (also under the BKL).
unsafe impl Sync for Ring {}

impl Ring {
    const fn new() -> Self {
        Ring {
            buf: core::cell::UnsafeCell::new([0; RING_SIZE]),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    fn push(&self, b: u8) {
        let h = self.head.load(Ordering::Relaxed);
        let t = self.tail.load(Ordering::Relaxed);
        let next = (h + 1) & RING_MASK;
        if next == t {
            return; // full: drop
        }
        unsafe {
            (*self.buf.get())[h] = b;
        }
        self.head.store(next, Ordering::Release);
    }

    fn input_ready(&self, len: usize, isig: bool) -> bool {
        let t = self.tail.load(Ordering::Relaxed);
        let h = self.head.load(Ordering::Acquire);
        let count = h.wrapping_sub(t) & RING_MASK;
        if count == 0 {
            return false;
        }
        if count >= len || count == RING_MASK {
            return true;
        }
        let buf = unsafe { &*self.buf.get() };
        (0..count).any(|i| {
            let b = buf[(t + i) & RING_MASK];
            b == b'\n' || (isig && b == CTRL_C)
        })
    }

    /// Canonical-mode readiness: true when the queued bytes contain a line
    /// terminator (newline, claimed ETX when `isig`, or VEOF `veof`), or the
    /// ring is full (a full ring is consumed line by line).
    fn canonical_ready(&self, isig: bool, veof: u8) -> bool {
        let t = self.tail.load(Ordering::Relaxed);
        let h = self.head.load(Ordering::Acquire);
        let count = h.wrapping_sub(t) & RING_MASK;
        if count == 0 {
            return false;
        }
        if count == RING_MASK {
            return true;
        }
        let buf = unsafe { &*self.buf.get() };
        (0..count).any(|i| {
            let b = buf[(t + i) & RING_MASK];
            b == b'\n' || (isig && b == CTRL_C) || b == veof
        })
    }

    fn flush(&self) {
        let h = self.head.load(Ordering::Acquire);
        self.tail.store(h, Ordering::Relaxed);
    }

    fn pop(&self) -> Option<u8> {
        let t = self.tail.load(Ordering::Relaxed);
        let h = self.head.load(Ordering::Acquire);
        if t == h {
            return None;
        }
        let b = unsafe { (*self.buf.get())[t] };
        self.tail.store((t + 1) & RING_MASK, Ordering::Relaxed);
        Some(b)
    }
}

static SHIFT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static EXTENDED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static CTRL_L: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static CTRL_R: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Global PS/2 kana-mode flag (default off). Only the keyboard driver and
/// `SYS_IOCTL` (`TIOCGKANA`/`TIOCSKANA`) touch it, under the BKL.
static KANA_MODE: AtomicBool = AtomicBool::new(false);
/// Pending PS/2 romaji prefix: byte 0 at bits 0..7, byte 1 at bits 8..15,
/// length at bits 16..23. At most two lowercase ASCII letters (a candidate is
/// always a proper prefix of a 1..=3-letter table entry).
static IME_PENDING: AtomicU32 = AtomicU32::new(0);
/// Serial romaji IME flag (default off), toggled by NUL on COM1 (Ctrl+Space
/// in the host terminal / QEMU stdio). Independent of the PS/2 `KANA_MODE`,
/// except that turning PS/2 kana off (`kana off` / `TIOCSKANA` 0) disables it
/// too.
static SERIAL_IME: AtomicBool = AtomicBool::new(false);
/// Pending serial romaji prefix (same encoding as `IME_PENDING`), kept
/// separate so PS/2 and serial input never combine into one word.
static SERIAL_PENDING: AtomicU32 = AtomicU32::new(0);

/// Kana IME table: each entry packs the romaji key (up to 3 lowercase
/// letters, 5 bits each in bits 0..14, length in bits 15..17) and the output
/// hiragana scalar pair (U+3040..U+30FF; `cp2 == 0` for single scalars) in
/// bits 24..39 and 40..55. Compact 8 bytes/entry (~1 KiB rodata).
const fn pack_romaji(s: &[u8]) -> u32 {
    let mut v = (s.len() as u32) << 15;
    let mut i = 0;
    while i < s.len() {
        v |= ((s[i] - b'a' + 1) as u32) << (i * 5);
        i += 1;
    }
    v
}

const fn ent(s: &[u8], cp1: u16, cp2: u16) -> u64 {
    pack_romaji(s) as u64 | ((cp1 as u64) << 24) | ((cp2 as u64) << 40)
}

static KANA_TABLE: &[u64] = &[
    // Vowels.
    ent(b"a", 0x3042, 0),
    ent(b"i", 0x3044, 0),
    ent(b"u", 0x3046, 0),
    ent(b"e", 0x3048, 0),
    ent(b"o", 0x304A, 0),
    // K.
    ent(b"ka", 0x304B, 0),
    ent(b"ki", 0x304D, 0),
    ent(b"ku", 0x304F, 0),
    ent(b"ke", 0x3051, 0),
    ent(b"ko", 0x3053, 0),
    // S (si/zi-style Kunrei accepted alongside Hepburn).
    ent(b"sa", 0x3055, 0),
    ent(b"si", 0x3057, 0),
    ent(b"shi", 0x3057, 0),
    ent(b"su", 0x3059, 0),
    ent(b"se", 0x305B, 0),
    ent(b"so", 0x305D, 0),
    // T.
    ent(b"ta", 0x305F, 0),
    ent(b"ti", 0x3061, 0),
    ent(b"chi", 0x3061, 0),
    ent(b"tu", 0x3064, 0),
    ent(b"tsu", 0x3064, 0),
    ent(b"te", 0x3066, 0),
    ent(b"to", 0x3068, 0),
    // N (standalone `n` is handled in the state machine).
    ent(b"na", 0x306A, 0),
    ent(b"ni", 0x306B, 0),
    ent(b"nu", 0x306C, 0),
    ent(b"ne", 0x306D, 0),
    ent(b"no", 0x306E, 0),
    // H (hu accepted).
    ent(b"ha", 0x306F, 0),
    ent(b"hi", 0x3072, 0),
    ent(b"hu", 0x3075, 0),
    ent(b"fu", 0x3075, 0),
    ent(b"he", 0x3078, 0),
    ent(b"ho", 0x307B, 0),
    // M.
    ent(b"ma", 0x307E, 0),
    ent(b"mi", 0x307F, 0),
    ent(b"mu", 0x3080, 0),
    ent(b"me", 0x3081, 0),
    ent(b"mo", 0x3082, 0),
    // Y.
    ent(b"ya", 0x3084, 0),
    ent(b"yu", 0x3086, 0),
    ent(b"yo", 0x3088, 0),
    // R.
    ent(b"ra", 0x3089, 0),
    ent(b"ri", 0x308A, 0),
    ent(b"ru", 0x308B, 0),
    ent(b"re", 0x308C, 0),
    ent(b"ro", 0x308D, 0),
    // W.
    ent(b"wa", 0x308F, 0),
    ent(b"wo", 0x3092, 0),
    // G.
    ent(b"ga", 0x304C, 0),
    ent(b"gi", 0x304E, 0),
    ent(b"gu", 0x3050, 0),
    ent(b"ge", 0x3052, 0),
    ent(b"go", 0x3054, 0),
    // Z (zi/ji).
    ent(b"za", 0x3056, 0),
    ent(b"zi", 0x3058, 0),
    ent(b"ji", 0x3058, 0),
    ent(b"zu", 0x305A, 0),
    ent(b"ze", 0x305C, 0),
    ent(b"zo", 0x305E, 0),
    // D (di/du).
    ent(b"da", 0x3060, 0),
    ent(b"di", 0x3062, 0),
    ent(b"du", 0x3065, 0),
    ent(b"de", 0x3067, 0),
    ent(b"do", 0x3069, 0),
    // B.
    ent(b"ba", 0x3070, 0),
    ent(b"bi", 0x3073, 0),
    ent(b"bu", 0x3076, 0),
    ent(b"be", 0x3079, 0),
    ent(b"bo", 0x307C, 0),
    // P.
    ent(b"pa", 0x3071, 0),
    ent(b"pi", 0x3074, 0),
    ent(b"pu", 0x3077, 0),
    ent(b"pe", 0x307A, 0),
    ent(b"po", 0x307D, 0),
    // Contracted sounds (Hepburn + Kunrei spellings).
    ent(b"kya", 0x304D, 0x3083),
    ent(b"kyu", 0x304D, 0x3085),
    ent(b"kyo", 0x304D, 0x3087),
    ent(b"gya", 0x304E, 0x3083),
    ent(b"gyu", 0x304E, 0x3085),
    ent(b"gyo", 0x304E, 0x3087),
    ent(b"sha", 0x3057, 0x3083),
    ent(b"shu", 0x3057, 0x3085),
    ent(b"sho", 0x3057, 0x3087),
    ent(b"sya", 0x3057, 0x3083),
    ent(b"syu", 0x3057, 0x3085),
    ent(b"syo", 0x3057, 0x3087),
    ent(b"ja", 0x3058, 0x3083),
    ent(b"ju", 0x3058, 0x3085),
    ent(b"jo", 0x3058, 0x3087),
    ent(b"zya", 0x3058, 0x3083),
    ent(b"zyu", 0x3058, 0x3085),
    ent(b"zyo", 0x3058, 0x3087),
    ent(b"jya", 0x3058, 0x3083),
    ent(b"jyu", 0x3058, 0x3085),
    ent(b"jyo", 0x3058, 0x3087),
    ent(b"cha", 0x3061, 0x3083),
    ent(b"chu", 0x3061, 0x3085),
    ent(b"cho", 0x3061, 0x3087),
    ent(b"tya", 0x3061, 0x3083),
    ent(b"tyu", 0x3061, 0x3085),
    ent(b"tyo", 0x3061, 0x3087),
    ent(b"nya", 0x306B, 0x3083),
    ent(b"nyu", 0x306B, 0x3085),
    ent(b"nyo", 0x306B, 0x3087),
    ent(b"hya", 0x3072, 0x3083),
    ent(b"hyu", 0x3072, 0x3085),
    ent(b"hyo", 0x3072, 0x3087),
    ent(b"bya", 0x3073, 0x3083),
    ent(b"byu", 0x3073, 0x3085),
    ent(b"byo", 0x3073, 0x3087),
    ent(b"pya", 0x3074, 0x3083),
    ent(b"pyu", 0x3074, 0x3085),
    ent(b"pyo", 0x3074, 0x3087),
    ent(b"mya", 0x307F, 0x3083),
    ent(b"myu", 0x307F, 0x3085),
    ent(b"myo", 0x307F, 0x3087),
    ent(b"rya", 0x308A, 0x3083),
    ent(b"ryu", 0x308A, 0x3085),
    ent(b"ryo", 0x308A, 0x3087),
];

fn pending_get(p: &AtomicU32) -> ([u8; 2], usize) {
    let v = p.load(Ordering::Relaxed);
    ([v as u8, (v >> 8) as u8], ((v >> 16) & 3) as usize)
}

fn pending_set(p: &AtomicU32, bytes: &[u8]) {
    debug_assert!(bytes.len() <= 2);
    let mut v = (bytes.len() as u32) << 16;
    if !bytes.is_empty() {
        v |= bytes[0] as u32;
    }
    if bytes.len() > 1 {
        v |= (bytes[1] as u32) << 8;
    }
    p.store(v, Ordering::Relaxed);
}

fn pending_clear(p: &AtomicU32) {
    p.store(0, Ordering::Relaxed);
}

/// Global PS/2 kana mode (`TIOCGKANA`).
pub fn kana_mode() -> bool {
    KANA_MODE.load(Ordering::Relaxed)
}

/// Set the global PS/2 kana mode (`TIOCSKANA`). Toggling clears any
/// uncommitted romaji prefix silently. Turning the mode off also disables the
/// serial romaji IME (and clears its pending prefix).
pub fn set_kana_mode(on: bool) {
    pending_clear(&IME_PENDING);
    KANA_MODE.store(on, Ordering::Relaxed);
    if !on {
        set_serial_ime(false);
    }
}

/// Toggle the global PS/2 kana mode (Ctrl+Space / Ctrl+Shift+Space / F2 in
/// `on_irq`). Clears any uncommitted romaji prefix and emits no input
/// byte/event.
pub fn toggle_kana_mode() {
    set_kana_mode(!kana_mode());
}

/// Enable/disable the serial romaji IME (NUL on COM1 toggles it). Clears the
/// serial pending prefix and emits no input byte/event.
fn set_serial_ime(on: bool) {
    pending_clear(&SERIAL_PENDING);
    SERIAL_IME.store(on, Ordering::Relaxed);
}

fn toggle_serial_ime() {
    set_serial_ime(!SERIAL_IME.load(Ordering::Relaxed));
}

fn emit_bytes(bytes: &[u8]) {
    let mut i = 0;
    while i < bytes.len() {
        RING.push(bytes[i]);
        crate::input::key(bytes[i] as u32);
        i += 1;
    }
}

fn emit_cp(cp: u32) {
    let mut b = [0u8; 4];
    let n = common::utf8_encode(cp, &mut b);
    emit_bytes(&b[..n]);
}

fn emit_ascii(b: u8) {
    RING.push(b);
    crate::input::key(b as u32);
}

fn kana_lookup(cand: &[u8]) -> Option<(u32, u32)> {
    let key = pack_romaji(cand);
    let mut i = 0;
    while i < KANA_TABLE.len() {
        let e = KANA_TABLE[i];
        if (e as u32 & 0x00FF_FFFF) == key {
            return Some((((e >> 24) & 0xFFFF) as u32, ((e >> 40) & 0xFFFF) as u32));
        }
        i += 1;
    }
    None
}

fn kana_prefix_exists(cand: &[u8]) -> bool {
    let mut i = 0;
    while i < KANA_TABLE.len() {
        let key = (KANA_TABLE[i] & 0x00FF_FFFF) as u32;
        let len = ((key >> 15) & 7) as usize;
        if len >= cand.len() {
            let mut j = 0;
            let mut ok = true;
            while j < cand.len() {
                let c = ((key >> (j * 5)) & 0x1F) as u8;
                if c != cand[j] - b'a' + 1 {
                    ok = false;
                    break;
                }
                j += 1;
            }
            if ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn emit_romaji(cp1: u32, cp2: u32) {
    emit_cp(cp1);
    if cp2 != 0 {
        emit_cp(cp2);
    }
}

/// Handle one lowercase ASCII letter in kana mode: complete a table entry,
/// extend a pending prefix, emit small っ on a doubled consonant, or commit
/// `n`/flush pending letters literally.
fn ime_lower(p: &AtomicU32, c: u8) {
    let (pending, plen) = pending_get(p);
    if plen == 1 && pending[0] == b'n' {
        if c == b'n' {
            emit_cp(0x3093); // ん (nn)
            pending_clear(p);
            return;
        }
        let vowel_or_y = matches!(c, b'a' | b'i' | b'u' | b'e' | b'o' | b'y');
        if !vowel_or_y {
            // Standalone n before a consonant commits ん, then the key is
            // processed from an empty prefix.
            emit_cp(0x3093);
            pending_clear(p);
            ime_lower(p, c);
            return;
        }
    }
    let mut cand = [0u8; 3];
    let mut i = 0;
    while i < plen {
        cand[i] = pending[i];
        i += 1;
    }
    let clen = plen + 1;
    cand[plen] = c;
    if let Some((cp1, cp2)) = kana_lookup(&cand[..clen]) {
        emit_romaji(cp1, cp2);
        pending_clear(p);
        return;
    }
    if kana_prefix_exists(&cand[..clen]) {
        pending_set(p, &cand[..clen]);
        return;
    }
    // Doubled consonant: っ and keep the consonant pending (kk -> っk).
    if plen == 1 && pending[0] == c && matches!(c, b'k' | b's' | b't' | b'p') {
        emit_cp(0x3063); // っ
        return;
    }
    // t + c: っ followed by a pending c (matchi -> まっち via ch).
    if plen == 1 && pending[0] == b't' && c == b'c' {
        emit_cp(0x3063);
        pending_set(p, b"c");
        return;
    }
    if plen > 0 {
        // Invalid continuation: flush the pending letters as literal ASCII
        // and retry this key from an empty prefix.
        let mut j = 0;
        while j < plen {
            emit_ascii(pending[j]);
            j += 1;
        }
        pending_clear(p);
        ime_lower(p, c);
        return;
    }
    // A lone lowercase letter with no romaji entry/prefix (e.g. l/q/v/x)
    // passes through as ASCII.
    emit_ascii(c);
}

/// Compose one translated key byte when kana mode is on:
/// - lowercase ASCII letters run through the romaji->hiragana IME;
/// - uppercase letters, digits, space, tab and other punctuation pass through
///   as ASCII (a pending prefix is flushed literally first, except a pending
///   `n` commits ん);
/// - `-` emits the long-vowel mark ー (a pending `n` commits ん first);
/// - ESC cancels a pending prefix and queues ESC;
/// - Enter flushes pending n as ん (or other pending letters as ASCII) and
///   queues a newline;
/// - Backspace cancels a pending prefix without queuing 0x08, else queues
///   0x08 (handled in `on_irq`).
fn kana_key(p: &AtomicU32, c: u8) {
    if c == 0x1b {
        pending_clear(p);
        emit_ascii(0x1b);
        return;
    }
    if c.is_ascii_lowercase() {
        ime_lower(p, c);
        return;
    }
    let (pending, plen) = pending_get(p);
    if plen == 1 && pending[0] == b'n' {
        emit_cp(0x3093);
        pending_clear(p);
    } else if plen > 0 {
        let mut j = 0;
        while j < plen {
            emit_ascii(pending[j]);
            j += 1;
        }
        pending_clear(p);
    }
    if c == b'-' {
        emit_cp(0x30FC); // ー
    } else {
        emit_ascii(c);
    }
}

fn kana_enter(p: &AtomicU32) {
    let (pending, plen) = pending_get(p);
    if plen == 1 && pending[0] == b'n' {
        emit_cp(0x3093);
        pending_clear(p);
    } else if plen > 0 {
        let mut j = 0;
        while j < plen {
            emit_ascii(pending[j]);
            j += 1;
        }
        pending_clear(p);
    }
}

/// ETX, the byte Ctrl-C delivers to stdin when no foreground process claims
/// the interrupt. Like a newline it completes a blocking `read(0)`.
pub const CTRL_C: u8 = 0x03;

/// Ctrl-C from any source: SIGINT to the console foreground process group,
/// or queue ETX for stdin when no process claims it (the shells treat ETX
/// like a cancelled line). The queued byte is mirrored into the input-event
/// ring as well (like every other translated byte), so the GUI compositor
/// can forward it to the focused pty, whose own ISIG discipline turns it
/// into SIGINT there. When the console ISIG path claims the key (a signal
/// was posted), neither ring sees the byte: the signal must not be doubled.
fn ctrl_c() {
    if !crate::process::console_isig() || !crate::process::on_ctrl_c() {
        RING.push(CTRL_C);
        crate::input::key(CTRL_C as u32);
    }
}

/// Ctrl-Z from any source: SIGTSTP to the console foreground process group.
/// With `ISIG` clear it is ordinary input (`0x1a`, mirrored into the
/// input-event ring like Ctrl-C); without a claiming foreground process
/// nothing is queued, as before.
fn ctrl_z() {
    if crate::process::console_isig() {
        crate::process::on_ctrl_z();
    } else {
        RING.push(0x1a);
        crate::input::key(0x1a);
    }
}

/// Drop every queued input byte (Ctrl-C/Ctrl-Z discard the partial line).
pub fn flush() {
    RING.flush();
}

/// Feed one byte received on COM1 through the same path as a translated
/// scancode. CR/LF both complete a line, DEL and BS both delete, ETX goes
/// through `process::on_interrupt_key`, and all other control bytes are
/// dropped. UTF-8 bytes (`>= 0x80`) pass through unchanged as data. Serial
/// input always discards any uncommitted PS/2 romaji prefix so the two paths
/// cannot combine.
///
/// NUL (0x00, what Ctrl+Space delivers in the host terminal / QEMU stdio)
/// silently toggles the serial romaji IME and clears its pending prefix; it
/// emits no data byte or `INPUT_KEY`. While that IME is on (default off),
/// lowercase ASCII runs through the same romaji->hiragana state machine as
/// the PS/2 IME with a separate pending prefix; other printable ASCII flushes
/// pending and is emitted (`-` becomes ー), Enter flushes pending and queues a
/// newline, BS/DEL cancel a pending prefix without queuing 0x08, ESC cancels
/// pending and queues ESC, UTF-8 clears pending and passes through unchanged,
/// and other C0 bytes clear pending and follow their normal path. With the
/// serial IME off, serial input bypasses the kana IME exactly as before.
/// Producer side only (IRQ4, IF=0).
pub fn inject_serial(b: u8) {
    pending_clear(&IME_PENDING);
    if b == 0x00 {
        toggle_serial_ime();
        return;
    }
    if SERIAL_IME.load(Ordering::Relaxed) {
        inject_serial_ime(b);
        return;
    }
    match b {
        0x03 => ctrl_c(),
        0x1a => ctrl_z(),
        0x0d | 0x0a => RING.push(b'\n'),
        0x08 | 0x7f => RING.push(0x08),
        // ESC is data for a raw tty (and is ignored by both shells).
        0x1b => RING.push(0x1b),
        b if b >= 0x80 => RING.push(b),
        b if b == b' ' || b.is_ascii_graphic() => RING.push(b),
        _ => {}
    }
}

/// Serial-side romaji IME byte dispatch (enabled by NUL on COM1). IRQ4 only
/// (IF=0, BKL); uses atomics plus the input ring/event queue, no allocation.
fn inject_serial_ime(b: u8) {
    match b {
        0x03 => {
            pending_clear(&SERIAL_PENDING);
            ctrl_c();
        }
        0x1a => {
            pending_clear(&SERIAL_PENDING);
            ctrl_z();
        }
        0x0d | 0x0a => {
            kana_enter(&SERIAL_PENDING);
            RING.push(b'\n');
        }
        0x08 | 0x7f => {
            if pending_get(&SERIAL_PENDING).1 > 0 {
                pending_clear(&SERIAL_PENDING);
            } else {
                RING.push(0x08);
            }
        }
        // ESC is data for a raw tty (and is ignored by both shells).
        0x1b => {
            pending_clear(&SERIAL_PENDING);
            RING.push(0x1b);
        }
        b if b >= 0x80 => {
            pending_clear(&SERIAL_PENDING);
            RING.push(b);
        }
        b if b == b' ' || b.is_ascii_graphic() => kana_key(&SERIAL_PENDING, b),
        _ => pending_clear(&SERIAL_PENDING),
    }
}

/// Discard whatever the 8042 output buffer holds (called once, IF=0, when the
/// keyboard interrupt moves to the I/O APIC).
pub fn drain_controller() {
    while KBD_STATUS.inb() & 1 != 0 {
        KBD_DATA.inb();
    }
}

/// IRQ1 handler: translate scancodes to characters and queue them.
pub fn on_irq() {
    if KBD_STATUS.inb() & 1 == 0 {
        return;
    }
    let sc = KBD_DATA.inb();
    if sc == 0xe0 {
        EXTENDED.store(true, Ordering::Relaxed);
        return;
    }
    if EXTENDED.swap(false, Ordering::Relaxed) {
        // Right Ctrl is E0 1D / E0 9D. Extended navigation keys emit the
        // standard ANSI/CSI byte sequences as ordinary data bytes into the
        // console ring and the INPUT_KEY event stream (so raw-mode apps and
        // the GUI terminals see the same bytes). Break codes (bit 7 set) and
        // unknown extended makes are consumed silently. Both the PS/2
        // set-1 translated codes QEMU/8042 delivers and the raw set-2
        // extended codes are accepted where they do not collide.
        match sc {
            0x1d => CTRL_R.store(true, Ordering::Relaxed),
            0x9d => CTRL_R.store(false, Ordering::Relaxed),
            // Up, Down, Right, Left.
            0x48 | 0x75 => emit_bytes(b"\x1b[A"),
            0x50 | 0x72 => emit_bytes(b"\x1b[B"),
            0x4d | 0x6d => emit_bytes(b"\x1b[C"),
            0x4b | 0x6b => emit_bytes(b"\x1b[D"),
            // Home, End.
            0x47 | 0x6c => emit_bytes(b"\x1b[H"),
            0x4f | 0x69 => emit_bytes(b"\x1b[F"),
            // Page Up, Page Down, Delete, Insert.
            0x49 => emit_bytes(b"\x1b[5~"),
            0x51 => emit_bytes(b"\x1b[6~"),
            0x53 => emit_bytes(b"\x1b[3~"),
            0x52 => emit_bytes(b"\x1b[2~"),
            _ => {}
        }
        return;
    }
    if sc & 0x80 != 0 {
        match sc {
            0xaa | 0xb6 => SHIFT.store(false, Ordering::Relaxed),
            0x9d => CTRL_L.store(false, Ordering::Relaxed),
            _ => {}
        }
        return;
    }
    let ctrl = CTRL_L.load(Ordering::Relaxed) || CTRL_R.load(Ordering::Relaxed);
    match sc {
        0x2a | 0x36 => SHIFT.store(true, Ordering::Relaxed),
        0x1d => CTRL_L.store(true, Ordering::Relaxed),
        0x0e => {
            // Kana mode: Backspace cancels a pending romaji prefix first;
            // otherwise it queues the erase byte as usual.
            if KANA_MODE.load(Ordering::Relaxed) && pending_get(&IME_PENDING).1 > 0 {
                pending_clear(&IME_PENDING);
            } else {
                RING.push(0x08);
                crate::input::key(0x08);
            }
        }
        0x1c => {
            if KANA_MODE.load(Ordering::Relaxed) {
                kana_enter(&IME_PENDING);
            }
            RING.push(b'\n');
            crate::input::key(b'\n' as u32);
        }
        // Ctrl+C: interrupt the foreground process, or queue ETX as input.
        0x2e if ctrl => ctrl_c(),
        // Ctrl+Z: stop the foreground process group (SIGTSTP).
        0x2c if ctrl => ctrl_z(),
        // F2 (make code 0x3c) is an alternate silent kana toggle; hosts
        // usually do not reserve it. Like Ctrl+Space it acts on make codes
        // only (break 0xbc returns above); F2 typematic repeats would toggle
        // on every repeat.
        0x3c => toggle_kana_mode(),
        // Ctrl+Space / Ctrl+Shift+Space (make code 0x39 only; break codes
        // returned above): toggle the global kana/IME mode silently. No
        // space byte or INPUT_KEY event is emitted for either Ctrl; Shift
        // does not change the toggle.
        0x39 if ctrl => toggle_kana_mode(),
        _ => {
            if let Some(c) = lookup(sc, SHIFT.load(Ordering::Relaxed)) {
                // Other Ctrl+letter combinations are dropped.
                if !(ctrl && c.is_ascii_alphabetic()) {
                    if KANA_MODE.load(Ordering::Relaxed) && !ctrl {
                        kana_key(&IME_PENDING, c);
                    } else {
                        RING.push(c);
                        crate::input::key(c as u32);
                    }
                }
            }
        }
    }
}

/// Non-consuming readiness query for a blocking byte-oriented read of up to
/// `len` bytes: true when the ring holds a newline, at least `len` bytes, or
/// is full (a full ring drops further input, so waiting longer would never
/// help). `isig` makes ETX a terminator too; with `ISIG` off it is data.
/// Consumer side only (IF=0 syscall context).
pub fn input_ready(len: usize, isig: bool) -> bool {
    RING.input_ready(len, isig)
}

/// Non-consuming canonical-readiness query for `poll`: the ring holds a
/// complete line terminator (newline, ETX with `isig`, or `veof`) or is full.
pub fn canonical_ready(isig: bool, veof: u8) -> bool {
    RING.canonical_ready(isig, veof)
}

/// Poll for the next translated character (shell side).
pub fn pop() -> Option<u8> {
    RING.pop()
}

fn lookup(sc: u8, shift: bool) -> Option<u8> {
    let (base, upper): (u8, u8) = match sc {
        0x01 => (0x1b, 0x1b),
        0x02 => (b'1', b'!'),
        0x03 => (b'2', b'@'),
        0x04 => (b'3', b'#'),
        0x05 => (b'4', b'$'),
        0x06 => (b'5', b'%'),
        0x07 => (b'6', b'^'),
        0x08 => (b'7', b'&'),
        0x09 => (b'8', b'*'),
        0x0a => (b'9', b'('),
        0x0b => (b'0', b')'),
        0x0c => (b'-', b'_'),
        0x0d => (b'=', b'+'),
        0x0f => (b'\t', b'\t'),
        0x10 => (b'q', b'Q'),
        0x11 => (b'w', b'W'),
        0x12 => (b'e', b'E'),
        0x13 => (b'r', b'R'),
        0x14 => (b't', b'T'),
        0x15 => (b'y', b'Y'),
        0x16 => (b'u', b'U'),
        0x17 => (b'i', b'I'),
        0x18 => (b'o', b'O'),
        0x19 => (b'p', b'P'),
        0x1a => (b'[', b'{'),
        0x1b => (b']', b'}'),
        0x1e => (b'a', b'A'),
        0x1f => (b's', b'S'),
        0x20 => (b'd', b'D'),
        0x21 => (b'f', b'F'),
        0x22 => (b'g', b'G'),
        0x23 => (b'h', b'H'),
        0x24 => (b'j', b'J'),
        0x25 => (b'k', b'K'),
        0x26 => (b'l', b'L'),
        0x27 => (b';', b':'),
        0x28 => (b'\'', b'"'),
        0x29 => (b'`', b'~'),
        0x2b => (b'\\', b'|'),
        0x2c => (b'z', b'Z'),
        0x2d => (b'x', b'X'),
        0x2e => (b'c', b'C'),
        0x2f => (b'v', b'V'),
        0x30 => (b'b', b'B'),
        0x31 => (b'n', b'N'),
        0x32 => (b'm', b'M'),
        0x33 => (b',', b'<'),
        0x34 => (b'.', b'>'),
        0x35 => (b'/', b'?'),
        0x39 => (b' ', b' '),
        _ => return None,
    };
    Some(if shift { upper } else { base })
}
