//! Small shared regular-expression engine (`ulib::regex`) for `grep`, `sed`
//! and `awk`.
//!
//! Supported subset:
//! - literals (UTF-8 aware for `.`, `?`, `*` and bracket expressions),
//!   `.` (one UTF-8 scalar/malformed unit), `*`, `+`, `?` (ERE; BRE also
//!   accepts GNU `\+`/`\?`), alternation `|` (ERE; BRE `\|`), grouping
//!   `(...)` (ERE; BRE `\(...\)`), anchors `^`/`$`, bracket expressions
//!   `[abc]`, `[a-z]`, `[^...]`, `[:alpha:]`/`[:digit:]`/`[:space:]` etc.
//!   (POSIX classes are ASCII/C-locale), and `\` escapes.
//! - Case-insensitive mode folds ASCII letters only (`-i`).
//!
//! Matching:
//! - `is_match` uses a Thompson NFA simulation (linear time, no
//!   backtracking) for existence/anchors.
//! - `find` uses a bounded backtracking VM (explicit step/stack limits) to
//!   return leftmost-first greedy match spans and up to 9 capture groups
//!   (used by `sed` replacements). Too-complex patterns return
//!   [`RegexError::TooComplex`] instead of hanging.
//! - Pattern length is capped at 256 bytes, compiled programs at 2048
//!   instructions, and captures at 9 groups.

#![allow(dead_code)]

use crate::alloc::boxed::Box;
use crate::alloc::vec::Vec;
use crate::{utf8_decode, utf8_unit_len};

pub const MAX_GROUPS: usize = 9;
const MAX_PATTERN: usize = 256;
const MAX_INST: usize = 2048;
const MAX_DEPTH: u8 = 32;
const MAX_BT: usize = 512;
const MAX_TRAIL: usize = 1024;
const STEP_LIMIT: usize = 200_000;
const CAP_SLOTS: usize = (MAX_GROUPS + 1) * 2;

const PC_ALPHA: u16 = 1 << 0;
const PC_DIGIT: u16 = 1 << 1;
const PC_ALNUM: u16 = 1 << 2;
const PC_SPACE: u16 = 1 << 3;
const PC_BLANK: u16 = 1 << 4;
const PC_UPPER: u16 = 1 << 5;
const PC_LOWER: u16 = 1 << 6;
const PC_XDIGIT: u16 = 1 << 7;
const PC_PUNCT: u16 = 1 << 8;
const PC_PRINT: u16 = 1 << 9;
const PC_GRAPH: u16 = 1 << 10;
const PC_CNTRL: u16 = 1 << 11;

#[derive(Clone, Copy)]
enum Inst {
    Lit([u8; 4], u8),
    Any,
    Class(u16),
    Split(u16, u16),
    Jmp(u16),
    Save(u8),
    AssertStart,
    AssertEnd,
    Match,
}

#[derive(Clone)]
struct ClassDef {
    neg: bool,
    ranges: Vec<(u32, u32)>,
    posix: u16,
}

enum Node {
    Empty,
    Lit([u8; 4], u8),
    Any,
    Class(u16),
    Start,
    End,
    Seq(Vec<Node>),
    Alt(Vec<Node>),
    Group(u8, Box<Node>),
    Star(Box<Node>),
    Plus(Box<Node>),
    Quest(Box<Node>),
}

pub enum RegexError {
    Syntax(&'static str),
    TooComplex,
}

impl RegexError {
    pub fn msg(&self) -> &'static str {
        match self {
            RegexError::Syntax(s) => s,
            RegexError::TooComplex => "regular expression too complex",
        }
    }
}

pub struct Regex {
    insts: Vec<Inst>,
    classes: Vec<ClassDef>,
    fold: bool,
}

#[derive(Clone, Copy)]
pub struct Match {
    pub start: usize,
    pub end: usize,
    pub groups: [Option<(usize, usize)>; MAX_GROUPS + 1],
}

fn read_unit(bytes: &[u8], pos: usize) -> ([u8; 4], u8) {
    let n = utf8_unit_len(&bytes[pos..]).clamp(1, 4);
    let mut b = [0u8; 4];
    b[..n].copy_from_slice(&bytes[pos..pos + n]);
    (b, n as u8)
}

fn unit_cp(unit: &[u8]) -> u32 {
    match utf8_decode(unit) {
        Some((cp, n)) if n == unit.len() => cp,
        _ => unit.first().copied().unwrap_or(0) as u32,
    }
}

fn fold_cp(cp: u32) -> u32 {
    if (b'A' as u32..=b'Z' as u32).contains(&cp) {
        cp + 32
    } else {
        cp
    }
}

struct Parser<'a> {
    pat: &'a [u8],
    pos: usize,
    ere: bool,
    groups: u8,
    depth: u8,
    classes: Vec<ClassDef>,
}

impl<'a> Parser<'a> {
    fn at_alt(&self) -> bool {
        if self.pos >= self.pat.len() {
            return false;
        }
        if self.ere {
            self.pat[self.pos] == b'|'
        } else {
            self.pos + 1 < self.pat.len()
                && self.pat[self.pos] == b'\\'
                && self.pat[self.pos + 1] == b'|'
        }
    }

    fn at_close(&self) -> bool {
        if self.pos >= self.pat.len() {
            return false;
        }
        if self.ere {
            self.pat[self.pos] == b')'
        } else {
            self.pos + 1 < self.pat.len()
                && self.pat[self.pos] == b'\\'
                && self.pat[self.pos + 1] == b')'
        }
    }

    fn at_quant(&self) -> Option<u8> {
        if self.pos >= self.pat.len() {
            return None;
        }
        let b = self.pat[self.pos];
        match b {
            b'*' => Some(b'*'),
            b'+' if self.ere => Some(b'+'),
            b'?' if self.ere => Some(b'?'),
            b'\\' if !self.ere && self.pos + 1 < self.pat.len() => match self.pat[self.pos + 1] {
                b'+' => Some(b'+'),
                b'?' => Some(b'?'),
                _ => None,
            },
            _ => None,
        }
    }

    fn consume_quant(&mut self) -> u8 {
        let q = self.at_quant().unwrap_or(0);
        self.pos += if !self.ere && q != 0 && self.pat[self.pos] == b'\\' {
            2
        } else {
            1
        };
        q
    }

    fn parse_alt(&mut self) -> Result<Node, RegexError> {
        let mut parts = Vec::new();
        parts.push(self.parse_seq()?);
        while self.at_alt() {
            self.pos += if self.ere { 1 } else { 2 };
            parts.push(self.parse_seq()?);
        }
        if parts.len() == 1 {
            Ok(parts.pop().unwrap_or(Node::Empty))
        } else {
            Ok(Node::Alt(parts))
        }
    }

    fn parse_seq(&mut self) -> Result<Node, RegexError> {
        let mut nodes = Vec::new();
        let mut first = true;
        loop {
            if self.pos >= self.pat.len() || self.at_alt() || self.at_close() {
                break;
            }
            let atom = self.parse_atom(first)?;
            first = false;
            let mut n = atom;
            while let Some(q) = self.at_quant() {
                let _ = self.consume_quant();
                n = match q {
                    b'*' => Node::Star(Box::new(n)),
                    b'+' => Node::Plus(Box::new(n)),
                    b'?' => Node::Quest(Box::new(n)),
                    _ => n,
                };
            }
            nodes.push(n);
        }
        if nodes.is_empty() {
            Ok(Node::Empty)
        } else if nodes.len() == 1 {
            Ok(nodes.pop().unwrap_or(Node::Empty))
        } else {
            Ok(Node::Seq(nodes))
        }
    }

    fn parse_atom(&mut self, first: bool) -> Result<Node, RegexError> {
        let b = self.pat[self.pos];
        if self.ere {
            match b {
                b'(' => {
                    if self.depth >= MAX_DEPTH {
                        return Err(RegexError::Syntax("too deeply nested"));
                    }
                    self.groups += 1;
                    if self.groups as usize > MAX_GROUPS {
                        return Err(RegexError::Syntax("too many groups"));
                    }
                    let g = self.groups;
                    self.pos += 1;
                    self.depth += 1;
                    let inner = self.parse_alt()?;
                    self.depth -= 1;
                    if !self.at_close() {
                        return Err(RegexError::Syntax("missing )"));
                    }
                    self.pos += 1;
                    Ok(Node::Group(g, Box::new(inner)))
                }
                b'[' => self.parse_class(),
                b'.' => {
                    self.pos += 1;
                    Ok(Node::Any)
                }
                b'^' if first => {
                    self.pos += 1;
                    Ok(Node::Start)
                }
                b'$' if self.dollar_is_anchor() => {
                    self.pos += 1;
                    Ok(Node::End)
                }
                b'\\' => {
                    if self.pos + 1 >= self.pat.len() {
                        return Err(RegexError::Syntax("trailing backslash"));
                    }
                    self.pos += 1;
                    let (bytes, len) = read_unit(self.pat, self.pos);
                    self.pos += len as usize;
                    Ok(Node::Lit(bytes, len))
                }
                b'*' | b'+' | b'?' => {
                    self.pos += 1;
                    let mut lit = [0u8; 4];
                    lit[0] = b;
                    Ok(Node::Lit(lit, 1))
                }
                _ => {
                    let (bytes, len) = read_unit(self.pat, self.pos);
                    self.pos += len as usize;
                    Ok(Node::Lit(bytes, len))
                }
            }
        } else {
            match b {
                b'\\' => {
                    if self.pos + 1 >= self.pat.len() {
                        return Err(RegexError::Syntax("trailing backslash"));
                    }
                    let nx = self.pat[self.pos + 1];
                    if nx == b'(' {
                        if self.depth >= MAX_DEPTH {
                            return Err(RegexError::Syntax("too deeply nested"));
                        }
                        self.groups += 1;
                        if self.groups as usize > MAX_GROUPS {
                            return Err(RegexError::Syntax("too many groups"));
                        }
                        let g = self.groups;
                        self.pos += 2;
                        self.depth += 1;
                        let inner = self.parse_alt()?;
                        self.depth -= 1;
                        if !self.at_close() {
                            return Err(RegexError::Syntax("missing \\)"));
                        }
                        self.pos += 2;
                        Ok(Node::Group(g, Box::new(inner)))
                    } else if nx == b')' {
                        Err(RegexError::Syntax("unmatched )"))
                    } else if nx == b'+' || nx == b'?' || nx == b'|' {
                        // Leading or repeated operator escape: literal.
                        self.pos += 2;
                        let mut lit = [0u8; 4];
                        lit[0] = nx;
                        Ok(Node::Lit(lit, 1))
                    } else {
                        self.pos += 1;
                        let (bytes, len) = read_unit(self.pat, self.pos);
                        self.pos += len as usize;
                        Ok(Node::Lit(bytes, len))
                    }
                }
                b'[' => self.parse_class(),
                b'.' => {
                    self.pos += 1;
                    Ok(Node::Any)
                }
                b'^' if first => {
                    self.pos += 1;
                    Ok(Node::Start)
                }
                b'$' if self.dollar_is_anchor() => {
                    self.pos += 1;
                    Ok(Node::End)
                }
                b'*' => {
                    self.pos += 1;
                    let mut lit = [0u8; 4];
                    lit[0] = b'*';
                    Ok(Node::Lit(lit, 1))
                }
                _ => {
                    let (bytes, len) = read_unit(self.pat, self.pos);
                    self.pos += len as usize;
                    Ok(Node::Lit(bytes, len))
                }
            }
        }
    }

    fn dollar_is_anchor(&self) -> bool {
        let next = self.pos + 1;
        if next >= self.pat.len() {
            return true;
        }
        if self.ere {
            self.pat[next] == b'|' || self.pat[next] == b')'
        } else {
            self.pat[next] == b'\\'
                && next + 1 < self.pat.len()
                && (self.pat[next + 1] == b'|' || self.pat[next + 1] == b')')
        }
    }

    fn parse_class(&mut self) -> Result<Node, RegexError> {
        self.pos += 1; // '['
        let mut neg = false;
        if self.pos < self.pat.len() && (self.pat[self.pos] == b'^' || self.pat[self.pos] == b'!') {
            neg = true;
            self.pos += 1;
        }
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        let mut posix = 0u16;
        let mut first = true;
        loop {
            if self.pos >= self.pat.len() {
                return Err(RegexError::Syntax("unmatched ["));
            }
            let b = self.pat[self.pos];
            if b == b']' && !first {
                self.pos += 1;
                break;
            }
            first = false;
            if b == b'[' && self.pos + 1 < self.pat.len() && self.pat[self.pos + 1] == b':' {
                let mut j = self.pos + 2;
                while j + 1 < self.pat.len() && !(self.pat[j] == b':' && self.pat[j + 1] == b']') {
                    j += 1;
                }
                if j + 1 < self.pat.len() {
                    let name = &self.pat[self.pos + 2..j];
                    let bit = match name {
                        b"alnum" => PC_ALNUM,
                        b"alpha" => PC_ALPHA,
                        b"blank" => PC_BLANK,
                        b"cntrl" => PC_CNTRL,
                        b"digit" => PC_DIGIT,
                        b"graph" => PC_GRAPH,
                        b"lower" => PC_LOWER,
                        b"print" => PC_PRINT,
                        b"punct" => PC_PUNCT,
                        b"space" => PC_SPACE,
                        b"upper" => PC_UPPER,
                        b"xdigit" => PC_XDIGIT,
                        _ => return Err(RegexError::Syntax("bad character class")),
                    };
                    posix |= bit;
                    self.pos = j + 2;
                    continue;
                }
            }
            if b == b'\\' && self.pos + 1 < self.pat.len() {
                self.pos += 1;
            }
            let (abytes, alen) = read_unit(self.pat, self.pos);
            let acp = unit_cp(&abytes[..alen as usize]);
            self.pos += alen as usize;
            if self.pos + 1 < self.pat.len()
                && self.pat[self.pos] == b'-'
                && self.pat[self.pos + 1] != b']'
            {
                self.pos += 1;
                if self.pat[self.pos] == b'\\' && self.pos + 1 < self.pat.len() {
                    self.pos += 1;
                }
                let (bbytes, blen) = read_unit(self.pat, self.pos);
                let bcp = unit_cp(&bbytes[..blen as usize]);
                self.pos += blen as usize;
                if acp > bcp {
                    return Err(RegexError::Syntax("invalid range"));
                }
                ranges.push((acp, bcp));
            } else {
                ranges.push((acp, acp));
            }
        }
        let id = self.classes.len();
        if id > u16::MAX as usize {
            return Err(RegexError::Syntax("pattern too complex"));
        }
        self.classes.push(ClassDef { neg, ranges, posix });
        Ok(Node::Class(id as u16))
    }
}

fn push_inst(insts: &mut Vec<Inst>, inst: Inst) -> Result<(), RegexError> {
    if insts.len() >= MAX_INST {
        return Err(RegexError::Syntax("pattern too complex"));
    }
    insts.push(inst);
    Ok(())
}

fn patch_split(insts: &mut [Inst], idx: usize, a: u16, b: u16) {
    if let Some(Inst::Split(x, y)) = insts.get_mut(idx) {
        *x = a;
        *y = b;
    }
}

fn patch_jmp(insts: &mut [Inst], idx: usize, target: u16) {
    if let Some(Inst::Jmp(t)) = insts.get_mut(idx) {
        *t = target;
    }
}

fn emit(node: &Node, insts: &mut Vec<Inst>) -> Result<(), RegexError> {
    match node {
        Node::Empty => Ok(()),
        Node::Lit(bytes, len) => push_inst(insts, Inst::Lit(*bytes, *len)),
        Node::Any => push_inst(insts, Inst::Any),
        Node::Class(id) => push_inst(insts, Inst::Class(*id)),
        Node::Start => push_inst(insts, Inst::AssertStart),
        Node::End => push_inst(insts, Inst::AssertEnd),
        Node::Seq(v) => {
            for n in v {
                emit(n, insts)?;
            }
            Ok(())
        }
        Node::Alt(v) => {
            if v.is_empty() {
                return Ok(());
            }
            let mut jmps: Vec<usize> = Vec::new();
            let count = v.len();
            for (idx, n) in v.iter().enumerate() {
                if idx + 1 < count {
                    let split_idx = insts.len();
                    push_inst(insts, Inst::Split(0, 0))?;
                    let left = insts.len() as u16;
                    emit(n, insts)?;
                    let jmp_idx = insts.len();
                    push_inst(insts, Inst::Jmp(0))?;
                    let right = insts.len() as u16;
                    patch_split(insts, split_idx, left, right);
                    jmps.push(jmp_idx);
                } else {
                    emit(n, insts)?;
                }
            }
            let end = insts.len() as u16;
            for j in jmps {
                patch_jmp(insts, j, end);
            }
            Ok(())
        }
        Node::Group(g, n) => {
            push_inst(insts, Inst::Save(2 * g))?;
            emit(n, insts)?;
            push_inst(insts, Inst::Save(2 * g + 1))
        }
        Node::Star(n) => {
            let split = insts.len();
            push_inst(insts, Inst::Split(0, 0))?;
            let body = insts.len() as u16;
            emit(n, insts)?;
            push_inst(insts, Inst::Jmp(split as u16))?;
            let after = insts.len() as u16;
            patch_split(insts, split, body, after);
            Ok(())
        }
        Node::Plus(n) => {
            let body = insts.len();
            emit(n, insts)?;
            let split = insts.len();
            push_inst(insts, Inst::Split(0, 0))?;
            push_inst(insts, Inst::Jmp(body as u16))?;
            let after = insts.len() as u16;
            patch_split(insts, split, body as u16, after);
            Ok(())
        }
        Node::Quest(n) => {
            let split = insts.len();
            push_inst(insts, Inst::Split(0, 0))?;
            let body = insts.len() as u16;
            emit(n, insts)?;
            let after = insts.len() as u16;
            patch_split(insts, split, body, after);
            Ok(())
        }
    }
}

pub fn compile(pattern: &[u8], extended: bool, fold: bool) -> Result<Regex, RegexError> {
    if pattern.len() > MAX_PATTERN {
        return Err(RegexError::Syntax("pattern too long"));
    }
    let mut p = Parser {
        pat: pattern,
        pos: 0,
        ere: extended,
        groups: 0,
        depth: 0,
        classes: Vec::new(),
    };
    let ast = p.parse_alt()?;
    if p.pos != pattern.len() {
        if p.at_close() {
            return Err(RegexError::Syntax("unmatched )"));
        }
        return Err(RegexError::Syntax("syntax error"));
    }
    let mut insts: Vec<Inst> = Vec::new();
    push_inst(&mut insts, Inst::Save(0))?;
    emit(&ast, &mut insts)?;
    push_inst(&mut insts, Inst::Save(1))?;
    push_inst(&mut insts, Inst::Match)?;
    Ok(Regex {
        insts,
        classes: p.classes,
        fold,
    })
}

impl Regex {
    fn class_matches(&self, id: u16, unit: &[u8]) -> bool {
        let Some(def) = self.classes.get(id as usize) else {
            return false;
        };
        let mut cp = unit_cp(unit);
        let mut m = false;
        for &(a, b) in &def.ranges {
            let (x, y, c) = if self.fold {
                (fold_cp(a), fold_cp(b), fold_cp(cp))
            } else {
                (a, b, cp)
            };
            if c >= x && c <= y {
                m = true;
                break;
            }
        }
        if !m && def.posix != 0 {
            if self.fold {
                cp = fold_cp(cp);
            }
            let f = def.posix;
            if (f & PC_ALPHA != 0 && cp < 128 && (cp as u8).is_ascii_alphabetic())
                || (f & PC_DIGIT != 0 && cp < 128 && (cp as u8).is_ascii_digit())
                || (f & PC_ALNUM != 0 && cp < 128 && (cp as u8).is_ascii_alphanumeric())
                || (f & PC_SPACE != 0 && matches!(cp, 0x20 | 0x09..=0x0d))
                || (f & PC_BLANK != 0 && matches!(cp, 0x20 | 0x09))
                || (f & PC_UPPER != 0 && cp < 128 && (cp as u8).is_ascii_lowercase())
                || (f & PC_LOWER != 0 && cp < 128 && (cp as u8).is_ascii_lowercase())
                || (f & PC_XDIGIT != 0 && cp < 128 && (cp as u8).is_ascii_hexdigit())
                || (f & PC_PUNCT != 0 && cp < 128 && (cp as u8).is_ascii_punctuation())
                || (f & PC_PRINT != 0 && (0x20..=0x7e).contains(&cp))
                || (f & PC_GRAPH != 0 && (0x21..=0x7e).contains(&cp))
                || (f & PC_CNTRL != 0 && (cp < 0x20 || cp == 0x7f))
            {
                m = true;
            }
        }
        m != def.neg
    }

    fn consuming_matches(&self, pc: usize, unit: &[u8]) -> bool {
        match self.insts.get(pc) {
            Some(Inst::Lit(bytes, len)) => {
                let n = *len as usize;
                if unit.len() != n {
                    return false;
                }
                if self.fold && n == 1 {
                    bytes[0].eq_ignore_ascii_case(&unit[0])
                } else {
                    &bytes[..n] == unit
                }
            }
            Some(Inst::Any) => !unit.is_empty(),
            Some(Inst::Class(id)) => self.class_matches(*id, unit),
            _ => false,
        }
    }

    /// Epsilon-closure of `raw` (plus unanchored start state 0) at `pos`.
    /// Returns true when a Match instruction is reachable.
    #[allow(clippy::too_many_arguments)]
    fn closure(
        &self,
        raw: &[u16],
        pos: usize,
        text_len: usize,
        out: &mut Vec<u16>,
        visited: &mut [u32],
        gen: u32,
        stack: &mut Vec<u16>,
    ) -> bool {
        stack.clear();
        stack.extend_from_slice(raw);
        stack.push(0);
        let mut matched = false;
        while let Some(pc) = stack.pop() {
            let pi = pc as usize;
            if pi >= self.insts.len() {
                continue;
            }
            if visited[pi] == gen {
                continue;
            }
            visited[pi] = gen;
            match self.insts[pi] {
                Inst::Split(a, b) => {
                    stack.push(b);
                    stack.push(a);
                }
                Inst::Jmp(a) => stack.push(a),
                Inst::Save(_) => stack.push(pc + 1),
                Inst::AssertStart => {
                    if pos == 0 {
                        stack.push(pc + 1);
                    }
                }
                Inst::AssertEnd => {
                    if pos == text_len {
                        stack.push(pc + 1);
                    }
                }
                Inst::Match => matched = true,
                _ => out.push(pc),
            }
        }
        matched
    }

    /// Linear-time NFA existence test (unanchored search over `text`).
    pub fn is_match(&self, text: &[u8]) -> bool {
        let n = self.insts.len();
        let mut visited: Vec<u32> = crate::alloc::vec![0u32; n];
        let mut raw: Vec<u16> = Vec::new();
        let mut out: Vec<u16> = Vec::new();
        let mut stack: Vec<u16> = Vec::new();
        let mut gen = 0u32;
        let mut pos = 0usize;
        loop {
            gen = gen.wrapping_add(1);
            if gen == 0 {
                for v in visited.iter_mut() {
                    *v = 0;
                }
                gen = 1;
            }
            out.clear();
            if self.closure(
                &raw,
                pos,
                text.len(),
                &mut out,
                &mut visited,
                gen,
                &mut stack,
            ) {
                return true;
            }
            if pos >= text.len() {
                return false;
            }
            let ulen = utf8_unit_len(&text[pos..]).max(1);
            let end = (pos + ulen).min(text.len());
            let unit = &text[pos..end];
            raw.clear();
            for &pc in &out {
                if self.consuming_matches(pc as usize, unit) {
                    raw.push(pc + 1);
                }
            }
            pos = end;
        }
    }

    fn run_at(&self, text: &[u8], start: usize) -> Result<Option<Match>, RegexError> {
        let mut caps = [u32::MAX; CAP_SLOTS];
        let mut trail = [Trail { slot: 0, old: 0 }; MAX_TRAIL];
        let mut tlen = 0usize;
        let mut bt = [BtFrame {
            pc: 0,
            pos: 0,
            trail: 0,
        }; MAX_BT];
        let mut btlen = 0usize;
        let mut pc = 0u16;
        let mut pos = start as u32;
        let mut steps = 0usize;
        'vm: loop {
            steps += 1;
            if steps > STEP_LIMIT {
                return Err(RegexError::TooComplex);
            }
            let inst = match self.insts.get(pc as usize) {
                Some(i) => *i,
                None => break 'vm,
            };
            let mut failed = false;
            match inst {
                Inst::Lit(_, _) | Inst::Any | Inst::Class(_) => {
                    if (pos as usize) >= text.len() {
                        failed = true;
                    } else {
                        let p = pos as usize;
                        let ulen = utf8_unit_len(&text[p..]).max(1);
                        let end = (p + ulen).min(text.len());
                        if self.consuming_matches(pc as usize, &text[p..end]) {
                            pos = end as u32;
                            pc += 1;
                        } else {
                            failed = true;
                        }
                    }
                }
                Inst::Split(a, b) => {
                    if btlen >= MAX_BT {
                        return Err(RegexError::TooComplex);
                    }
                    bt[btlen] = BtFrame {
                        pc: b,
                        pos,
                        trail: tlen as u16,
                    };
                    btlen += 1;
                    pc = a;
                    failed = false;
                }
                Inst::Jmp(a) => {
                    pc = a;
                    failed = false;
                }
                Inst::Save(slot) => {
                    let si = slot as usize;
                    if si < CAP_SLOTS {
                        if tlen >= MAX_TRAIL {
                            return Err(RegexError::TooComplex);
                        }
                        trail[tlen] = Trail {
                            slot: si as u8,
                            old: caps[si],
                        };
                        tlen += 1;
                        caps[si] = pos;
                    }
                    pc += 1;
                    failed = false;
                }
                Inst::AssertStart => {
                    if pos == 0 {
                        pc += 1;
                        failed = false;
                    } else {
                        failed = true;
                    }
                }
                Inst::AssertEnd => {
                    if pos as usize == text.len() {
                        pc += 1;
                        failed = false;
                    } else {
                        failed = true;
                    }
                }
                Inst::Match => {
                    let mut groups: [Option<(usize, usize)>; MAX_GROUPS + 1] =
                        [None; MAX_GROUPS + 1];
                    let mut g = 0usize;
                    while g <= MAX_GROUPS {
                        let a = caps[2 * g];
                        let b = caps[2 * g + 1];
                        if a != u32::MAX && b != u32::MAX {
                            groups[g] = Some((a as usize, b as usize));
                        }
                        g += 1;
                    }
                    let (s, e) = match groups[0] {
                        Some(span) => span,
                        None => (start, pos as usize),
                    };
                    return Ok(Some(Match {
                        start: s,
                        end: e,
                        groups,
                    }));
                }
            }
            if failed {
                if btlen == 0 {
                    break 'vm;
                }
                btlen -= 1;
                let f = bt[btlen];
                while tlen > f.trail as usize {
                    tlen -= 1;
                    let tr = trail[tlen];
                    caps[tr.slot as usize] = tr.old;
                }
                pc = f.pc;
                pos = f.pos;
                continue 'vm;
            }
        }
        Ok(None)
    }

    /// Leftmost-first bounded backtracking search from byte offset `from`.
    pub fn find(&self, text: &[u8], from: usize) -> Result<Option<Match>, RegexError> {
        if from > text.len() {
            return Ok(None);
        }
        let mut start = from;
        loop {
            if let Some(m) = self.run_at(text, start)? {
                return Ok(Some(m));
            }
            if start >= text.len() {
                return Ok(None);
            }
            let step = utf8_unit_len(&text[start..]).max(1);
            start = (start + step).min(text.len() + 1);
            if start > text.len() {
                return Ok(None);
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Trail {
    slot: u8,
    old: u32,
}

#[derive(Clone, Copy)]
struct BtFrame {
    pc: u16,
    pos: u32,
    trail: u16,
}
