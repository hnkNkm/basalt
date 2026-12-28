//! Minimal awk: `awk [-F SEP] 'PROGRAM' [FILE...]`.
//!
//! Supported: `-F SEP` (one byte, or `\t`), `$0`/`$1..$NF`, `NF`, `NR`,
//! `FS`, `OFS`, `ORS`, `BEGIN`/`END`, `[PATTERN] { ACTION }` where PATTERN
//! is `/regex/`, an expression, or omitted and a missing ACTION means
//! `print $0`, `print`, `printf` (the ulib format engine), `if`/`else`,
//! `while`, `for (init; cond; incr)`, `for (k in arr)`, blocks, `next`,
//! `exit [N]`, variables and i64 arithmetic (wrapping, the `arith.rs`
//! operator set plus `~`/`!~` and `in`), field assignment (rebuilds `$0`
//! with OFS), and bounded associative arrays (4 arrays x 16 entries, key <=
//! 32 B). No `-f`, `-v`, `getline`, `delete`, `do`, `break`/`continue`,
//! ternary, floating point, function calls, or regex FS (documented
//! limits). Assigning `NF` changes the variable only (it does not resize
//! the fields). Numbers are i64 only; division/modulo by zero is a runtime
//! error. Comparisons are numeric when both operands are strict decimal
//! integers and bytewise otherwise; implicit concatenation is by
//! juxtaposition.
//!
//! Limits: program 8 KiB / 1024 tokens / 512 AST nodes, input line 8 KiB,
//! 64 fields, 64 scalar variables (names 24 B), 4 arrays x 16 entries,
//! 16 regexes (BRE via `user/src/regex.rs`). Exit status: 0 success, 1 I/O
//! or runtime error, 2 usage/syntax/regex error. Errors go to stderr as
//! `awk: <reason>`.

#![no_std]
#![no_main]

#[path = "../regex.rs"]
mod regex;

use core::cmp::Ordering;
use core::ffi::{c_char, CStr};
use regex::{compile, Regex};
use ulib::alloc::boxed::Box;
use ulib::alloc::vec::Vec;
use ulib::{
    arg, close, exit, open_cstr, read, stat, write_all, Stat, KIND_DIR, O_RDONLY, STDERR_FILENO,
    STDIN_FILENO, STDOUT_FILENO,
};

const SCRIPT_MAX: usize = 8192;
const MAX_TOKENS: usize = 1024;
const MAX_NODES: usize = 512;
const MAX_NAMES: usize = 64;
const NAME_MAX: usize = 24;
const MAX_ARRAYS: usize = 4;
const MAX_ARR_ENTRIES: usize = 16;
const KEY_MAX: usize = 32;
const MAX_REGEX: usize = 16;
const LINE_MAX: usize = 8192;
const MAX_FIELDS: usize = 64;

// Builtin scalar variable ids, pre-interned in this order.
const V_FS: u16 = 0;
const V_OFS: u16 = 1;
const V_ORS: u16 = 2;
const V_NR: u16 = 3;
const V_NF: u16 = 4;
const BUILTIN_NAMES: [&[u8]; 5] = [b"FS", b"OFS", b"ORS", b"NR", b"NF"];

enum Err {
    Syntax(&'static str),
    Runtime(&'static str),
    Reported,
}

#[derive(Clone, Copy, PartialEq)]
enum Op {
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Comma,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    Amp,
    Pipe,
    AndAnd,
    OrOr,
    Bang,
    Tilde,
    NotTilde,
    Eq,
    EqEq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Shl,
    Shr,
    Inc,
    Dec,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    PercentEq,
    Dollar,
}

#[derive(Clone)]
enum Tok {
    Ident(Vec<u8>),
    Num(i64),
    Str(Vec<u8>),
    Regex(Vec<u8>),
    Op(Op),
    Sep,
    Eof,
}

fn is_keyword(name: &[u8]) -> bool {
    matches!(
        name,
        b"BEGIN"
            | b"END"
            | b"if"
            | b"else"
            | b"while"
            | b"for"
            | b"in"
            | b"print"
            | b"printf"
            | b"next"
            | b"exit"
    )
}

fn tokenize(src: &[u8]) -> Result<Vec<Tok>, Err> {
    let mut toks: Vec<Tok> = Vec::new();
    let mut i = 0usize;
    // True when the previous token ends a value, so `/` is division.
    let mut prev_value = false;
    while i < src.len() {
        let b = src[i];
        if b == b' ' || b == b'\t' || b == b'\r' {
            i += 1;
            continue;
        }
        if b == b'#' {
            while i < src.len() && src[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if toks.len() >= MAX_TOKENS {
            return Err(Err::Syntax("program too large"));
        }
        if b == b'\n' || b == b';' {
            toks.push(Tok::Sep);
            prev_value = false;
            i += 1;
            continue;
        }
        if b == b'"' {
            i += 1;
            let mut s: Vec<u8> = Vec::new();
            let mut closed = false;
            while i < src.len() {
                let c = src[i];
                if c == b'"' {
                    i += 1;
                    closed = true;
                    break;
                }
                if c == b'\\' && i + 1 < src.len() {
                    let nx = src[i + 1];
                    match nx {
                        b'n' => s.push(b'\n'),
                        b't' => s.push(b'\t'),
                        b'r' => s.push(b'\r'),
                        b'\\' => s.push(b'\\'),
                        b'"' => s.push(b'"'),
                        b'/' => s.push(b'/'),
                        _ => s.push(nx),
                    }
                    i += 2;
                } else {
                    s.push(c);
                    i += 1;
                }
            }
            if !closed {
                return Err(Err::Syntax("unterminated string"));
            }
            toks.push(Tok::Str(s));
            prev_value = true;
            continue;
        }
        if b.is_ascii_digit() {
            let mut v: i64 = 0;
            while i < src.len() && src[i].is_ascii_digit() {
                v = v.wrapping_mul(10).wrapping_add((src[i] - b'0') as i64);
                i += 1;
            }
            toks.push(Tok::Num(v));
            prev_value = true;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < src.len() && (src[i].is_ascii_alphanumeric() || src[i] == b'_') {
                i += 1;
            }
            let name = &src[start..i];
            toks.push(Tok::Ident(name.to_vec()));
            prev_value = !is_keyword(name);
            continue;
        }
        if b == b'/' && !prev_value {
            i += 1;
            let mut pat: Vec<u8> = Vec::new();
            let mut closed = false;
            while i < src.len() {
                let c = src[i];
                if c == b'/' {
                    i += 1;
                    closed = true;
                    break;
                }
                if c == b'\\' && i + 1 < src.len() {
                    let nx = src[i + 1];
                    if nx == b'/' {
                        pat.push(b'/');
                    } else {
                        pat.push(b'\\');
                        pat.push(nx);
                    }
                    i += 2;
                } else if c == b'\n' {
                    return Err(Err::Syntax("unterminated regex"));
                } else {
                    pat.push(c);
                    i += 1;
                }
            }
            if !closed {
                return Err(Err::Syntax("unterminated regex"));
            }
            toks.push(Tok::Regex(pat));
            prev_value = true;
            continue;
        }
        let two = if i + 1 < src.len() {
            match (src[i], src[i + 1]) {
                (b'=', b'=') => Some(Op::EqEq),
                (b'!', b'=') => Some(Op::Ne),
                (b'<', b'=') => Some(Op::Le),
                (b'>', b'=') => Some(Op::Ge),
                (b'&', b'&') => Some(Op::AndAnd),
                (b'|', b'|') => Some(Op::OrOr),
                (b'<', b'<') => Some(Op::Shl),
                (b'>', b'>') => Some(Op::Shr),
                (b'+', b'+') => Some(Op::Inc),
                (b'-', b'-') => Some(Op::Dec),
                (b'+', b'=') => Some(Op::PlusEq),
                (b'-', b'=') => Some(Op::MinusEq),
                (b'*', b'=') => Some(Op::StarEq),
                (b'/', b'=') => Some(Op::SlashEq),
                (b'%', b'=') => Some(Op::PercentEq),
                (b'!', b'~') => Some(Op::NotTilde),
                _ => None,
            }
        } else {
            None
        };
        if let Some(op) = two {
            toks.push(Tok::Op(op));
            prev_value = matches!(op, Op::Inc | Op::Dec);
            i += 2;
            continue;
        }
        let one = match b {
            b'{' => Op::LBrace,
            b'}' => Op::RBrace,
            b'(' => Op::LParen,
            b')' => Op::RParen,
            b'[' => Op::LBracket,
            b']' => Op::RBracket,
            b',' => Op::Comma,
            b'+' => Op::Plus,
            b'-' => Op::Minus,
            b'*' => Op::Star,
            b'/' => Op::Slash,
            b'%' => Op::Percent,
            b'^' => Op::Caret,
            b'&' => Op::Amp,
            b'|' => Op::Pipe,
            b'!' => Op::Bang,
            b'~' => Op::Tilde,
            b'=' => Op::Eq,
            b'<' => Op::Lt,
            b'>' => Op::Gt,
            b'$' => Op::Dollar,
            _ => return Err(Err::Syntax("unexpected character")),
        };
        toks.push(Tok::Op(one));
        prev_value = matches!(one, Op::RParen | Op::RBracket);
        i += 1;
    }
    toks.push(Tok::Eof);
    Ok(toks)
}

#[derive(Clone, Copy)]
enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Shl,
    Shr,
    BitAnd,
    BitXor,
    BitOr,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    Concat,
}

enum Expr {
    Num(i64),
    Str(Vec<u8>),
    Var(u16),
    Field(Box<Expr>),
    ArrElem(u8, Box<Expr>),
    Regex(u8),
    Unary(u8, Box<Expr>),
    Bin(BinOp, Box<Expr>, Box<Expr>),
    AssignVar(u16, u8, Box<Expr>),
    AssignArr(u8, Box<Expr>, u8, Box<Expr>),
    AssignField(Box<Expr>, u8, Box<Expr>),
    IncDecVar(u16, i64, bool),
    IncDecArr(u8, Box<Expr>, i64, bool),
    IncDecField(Box<Expr>, i64, bool),
    Match(bool, Box<Expr>, u8),
    In(Box<Expr>, u8),
}

enum Stmt {
    Block(Vec<Stmt>),
    Print(Vec<Expr>),
    Printf(Expr, Vec<Expr>),
    If(Expr, Box<Stmt>, Option<Box<Stmt>>),
    While(Expr, Box<Stmt>),
    For(Option<Expr>, Option<Expr>, Option<Expr>, Box<Stmt>),
    ForIn(u16, u8, Box<Stmt>),
    Next,
    Exit(Option<Expr>),
    Expr(Expr),
}

enum Item {
    Begin(Stmt),
    End(Stmt),
    Rule(Option<Expr>, Option<Stmt>),
}

struct Program {
    items: Vec<Item>,
    nscalar: u16,
    narrays: u8,
    regexes: Vec<Regex>,
}

enum NameKind {
    Scalar(u16),
    Array(u8),
}

struct NameSlot {
    name: Vec<u8>,
    kind: NameKind,
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    names: Vec<NameSlot>,
    nscalar: u16,
    narrays: u8,
    regexes: Vec<Regex>,
    nodes: usize,
}

impl Parser {
    fn peek(&self) -> Tok {
        self.toks.get(self.pos).cloned().unwrap_or(Tok::Eof)
    }

    fn peek_op(&self, op: Op) -> bool {
        matches!(self.toks.get(self.pos), Some(Tok::Op(o)) if *o == op)
    }

    fn peek_ident(&self, kw: &[u8]) -> bool {
        matches!(self.toks.get(self.pos), Some(Tok::Ident(n)) if n == kw)
    }

    fn eat_op(&mut self, op: Op) -> bool {
        if self.peek_op(op) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_op(&mut self, op: Op) -> Result<(), Err> {
        if self.eat_op(op) {
            Ok(())
        } else {
            Err(Err::Syntax("syntax error"))
        }
    }

    fn eat_seps(&mut self) {
        while matches!(self.toks.get(self.pos), Some(Tok::Sep)) {
            self.pos += 1;
        }
    }

    fn expect_sep(&mut self) -> Result<(), Err> {
        if matches!(self.toks.get(self.pos), Some(Tok::Sep)) {
            self.pos += 1;
            Ok(())
        } else {
            Err(Err::Syntax("syntax error"))
        }
    }

    fn at_stmt_end(&self) -> bool {
        matches!(
            self.toks.get(self.pos),
            None | Some(Tok::Sep) | Some(Tok::Eof) | Some(Tok::Op(Op::RBrace))
        )
    }

    fn node(&mut self) -> Result<(), Err> {
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(Err::Syntax("program too large"));
        }
        Ok(())
    }

    fn find_name(&self, name: &[u8]) -> Option<usize> {
        self.names.iter().position(|n| n.name.as_slice() == name)
    }

    fn scalar_id(&mut self, name: &[u8]) -> Result<u16, Err> {
        if name.len() > NAME_MAX {
            return Err(Err::Syntax("variable name too long"));
        }
        if let Some(i) = self.find_name(name) {
            return match self.names[i].kind {
                NameKind::Scalar(id) => Ok(id),
                NameKind::Array(_) => Err(Err::Syntax("name used as both scalar and array")),
            };
        }
        if self.nscalar as usize >= MAX_NAMES {
            return Err(Err::Syntax("too many variables"));
        }
        let id = self.nscalar;
        self.nscalar += 1;
        self.names.push(NameSlot {
            name: name.to_vec(),
            kind: NameKind::Scalar(id),
        });
        Ok(id)
    }

    fn array_id(&mut self, name: &[u8]) -> Result<u8, Err> {
        if name.len() > NAME_MAX {
            return Err(Err::Syntax("variable name too long"));
        }
        if let Some(i) = self.find_name(name) {
            return match self.names[i].kind {
                NameKind::Array(a) => Ok(a),
                NameKind::Scalar(_) => Err(Err::Syntax("name used as both scalar and array")),
            };
        }
        if self.narrays >= MAX_ARRAYS as u8 {
            return Err(Err::Syntax("too many arrays"));
        }
        let a = self.narrays;
        self.narrays += 1;
        self.names.push(NameSlot {
            name: name.to_vec(),
            kind: NameKind::Array(a),
        });
        Ok(a)
    }

    fn compile_regex(&mut self, pat: &[u8]) -> Result<u8, Err> {
        if self.regexes.len() >= MAX_REGEX {
            return Err(Err::Syntax("too many regexes"));
        }
        let re = compile(pat, false, false).map_err(|e| Err::Syntax(e.msg()))?;
        self.regexes.push(re);
        Ok((self.regexes.len() - 1) as u8)
    }

    fn starts_primary(&self) -> bool {
        match self.toks.get(self.pos) {
            Some(Tok::Num(_)) | Some(Tok::Str(_)) | Some(Tok::Regex(_)) => true,
            Some(Tok::Ident(n)) => !is_keyword(n),
            Some(Tok::Op(o)) => matches!(o, Op::LParen | Op::Dollar),
            _ => false,
        }
    }

    fn starts_expr(&self) -> bool {
        self.starts_primary()
            || matches!(
                self.toks.get(self.pos),
                Some(Tok::Op(Op::Bang))
                    | Some(Tok::Op(Op::Minus))
                    | Some(Tok::Op(Op::Plus))
                    | Some(Tok::Op(Op::Inc))
                    | Some(Tok::Op(Op::Dec))
            )
    }

    fn parse_primary(&mut self) -> Result<Expr, Err> {
        let t = self.peek();
        match t {
            Tok::Num(v) => {
                self.pos += 1;
                self.node()?;
                Ok(Expr::Num(v))
            }
            Tok::Str(s) => {
                self.pos += 1;
                self.node()?;
                Ok(Expr::Str(s))
            }
            Tok::Regex(p) => {
                self.pos += 1;
                let idx = self.compile_regex(&p)?;
                self.node()?;
                Ok(Expr::Regex(idx))
            }
            Tok::Ident(name) => {
                if is_keyword(&name) {
                    return Err(Err::Syntax("syntax error"));
                }
                self.pos += 1;
                if self.peek_op(Op::LParen) {
                    return Err(Err::Syntax("function calls unsupported"));
                }
                if self.eat_op(Op::LBracket) {
                    let a = self.array_id(&name)?;
                    let key = self.parse_expr()?;
                    self.expect_op(Op::RBracket)?;
                    self.node()?;
                    Ok(Expr::ArrElem(a, Box::new(key)))
                } else {
                    let id = self.scalar_id(&name)?;
                    self.node()?;
                    Ok(Expr::Var(id))
                }
            }
            Tok::Op(Op::LParen) => {
                self.pos += 1;
                let e = self.parse_expr()?;
                self.expect_op(Op::RParen)?;
                Ok(e)
            }
            Tok::Op(Op::Dollar) => {
                self.pos += 1;
                let inner = self.parse_primary()?;
                self.node()?;
                Ok(Expr::Field(Box::new(inner)))
            }
            _ => Err(Err::Syntax("syntax error")),
        }
    }

    fn make_incdec(&mut self, e: Expr, delta: i64, prefix: bool) -> Result<Expr, Err> {
        self.node()?;
        match e {
            Expr::Var(v) => Ok(Expr::IncDecVar(v, delta, prefix)),
            Expr::ArrElem(a, k) => Ok(Expr::IncDecArr(a, k, delta, prefix)),
            Expr::Field(f) => Ok(Expr::IncDecField(f, delta, prefix)),
            _ => Err(Err::Syntax("syntax error")),
        }
    }

    fn parse_postfix(&mut self) -> Result<Expr, Err> {
        let mut e = self.parse_primary()?;
        loop {
            let delta = if self.eat_op(Op::Inc) {
                1
            } else if self.eat_op(Op::Dec) {
                -1
            } else {
                break;
            };
            e = self.make_incdec(e, delta, false)?;
        }
        Ok(e)
    }

    fn parse_unary(&mut self) -> Result<Expr, Err> {
        if self.eat_op(Op::Bang) {
            let e = self.parse_unary()?;
            self.node()?;
            return Ok(Expr::Unary(b'!', Box::new(e)));
        }
        if self.eat_op(Op::Minus) {
            let e = self.parse_unary()?;
            self.node()?;
            return Ok(Expr::Unary(b'-', Box::new(e)));
        }
        if self.eat_op(Op::Plus) {
            let e = self.parse_unary()?;
            self.node()?;
            return Ok(Expr::Unary(b'+', Box::new(e)));
        }
        if self.eat_op(Op::Inc) {
            let e = self.parse_unary()?;
            return self.make_incdec(e, 1, true);
        }
        if self.eat_op(Op::Dec) {
            let e = self.parse_unary()?;
            return self.make_incdec(e, -1, true);
        }
        self.parse_postfix()
    }

    fn parse_mul(&mut self) -> Result<Expr, Err> {
        let mut e = self.parse_unary()?;
        loop {
            let op = if self.eat_op(Op::Star) {
                BinOp::Mul
            } else if self.eat_op(Op::Slash) {
                BinOp::Div
            } else if self.eat_op(Op::Percent) {
                BinOp::Mod
            } else {
                break;
            };
            let r = self.parse_unary()?;
            self.node()?;
            e = Expr::Bin(op, Box::new(e), Box::new(r));
        }
        Ok(e)
    }

    fn parse_add(&mut self) -> Result<Expr, Err> {
        let mut e = self.parse_mul()?;
        loop {
            let op = if self.eat_op(Op::Plus) {
                BinOp::Add
            } else if self.eat_op(Op::Minus) {
                BinOp::Sub
            } else {
                break;
            };
            let r = self.parse_mul()?;
            self.node()?;
            e = Expr::Bin(op, Box::new(e), Box::new(r));
        }
        Ok(e)
    }

    fn parse_concat(&mut self) -> Result<Expr, Err> {
        let mut e = self.parse_add()?;
        while self.starts_primary() {
            let r = self.parse_add()?;
            self.node()?;
            e = Expr::Bin(BinOp::Concat, Box::new(e), Box::new(r));
        }
        Ok(e)
    }

    fn parse_shift(&mut self) -> Result<Expr, Err> {
        let mut e = self.parse_concat()?;
        loop {
            let op = if self.eat_op(Op::Shl) {
                BinOp::Shl
            } else if self.eat_op(Op::Shr) {
                BinOp::Shr
            } else {
                break;
            };
            let r = self.parse_concat()?;
            self.node()?;
            e = Expr::Bin(op, Box::new(e), Box::new(r));
        }
        Ok(e)
    }

    fn parse_bitand(&mut self) -> Result<Expr, Err> {
        let mut e = self.parse_shift()?;
        while self.eat_op(Op::Amp) {
            let r = self.parse_shift()?;
            self.node()?;
            e = Expr::Bin(BinOp::BitAnd, Box::new(e), Box::new(r));
        }
        Ok(e)
    }

    fn parse_bitxor(&mut self) -> Result<Expr, Err> {
        let mut e = self.parse_bitand()?;
        while self.eat_op(Op::Caret) {
            let r = self.parse_bitand()?;
            self.node()?;
            e = Expr::Bin(BinOp::BitXor, Box::new(e), Box::new(r));
        }
        Ok(e)
    }

    fn parse_bitor(&mut self) -> Result<Expr, Err> {
        let mut e = self.parse_bitxor()?;
        while self.eat_op(Op::Pipe) {
            let r = self.parse_bitxor()?;
            self.node()?;
            e = Expr::Bin(BinOp::BitOr, Box::new(e), Box::new(r));
        }
        Ok(e)
    }

    fn parse_rel(&mut self) -> Result<Expr, Err> {
        let mut e = self.parse_bitor()?;
        loop {
            let op = if self.eat_op(Op::EqEq) {
                BinOp::Eq
            } else if self.eat_op(Op::Ne) {
                BinOp::Ne
            } else if self.eat_op(Op::Lt) {
                BinOp::Lt
            } else if self.eat_op(Op::Le) {
                BinOp::Le
            } else if self.eat_op(Op::Gt) {
                BinOp::Gt
            } else if self.eat_op(Op::Ge) {
                BinOp::Ge
            } else {
                break;
            };
            let r = self.parse_bitor()?;
            self.node()?;
            e = Expr::Bin(op, Box::new(e), Box::new(r));
        }
        Ok(e)
    }

    fn parse_match(&mut self) -> Result<Expr, Err> {
        let mut e = self.parse_rel()?;
        loop {
            let neg = if self.eat_op(Op::Tilde) {
                false
            } else if self.eat_op(Op::NotTilde) {
                true
            } else {
                break;
            };
            let r = self.parse_rel()?;
            let idx = match r {
                Expr::Regex(i) => i,
                _ => return Err(Err::Syntax("regex required after ~")),
            };
            self.node()?;
            e = Expr::Match(neg, Box::new(e), idx);
        }
        Ok(e)
    }

    fn parse_in(&mut self) -> Result<Expr, Err> {
        let mut e = self.parse_match()?;
        while self.peek_ident(b"in") {
            self.pos += 1;
            let Tok::Ident(name) = self.peek() else {
                return Err(Err::Syntax("syntax error"));
            };
            self.pos += 1;
            let a = self.array_id(&name)?;
            self.node()?;
            e = Expr::In(Box::new(e), a);
        }
        Ok(e)
    }

    fn parse_and(&mut self) -> Result<Expr, Err> {
        let mut e = self.parse_in()?;
        while self.eat_op(Op::AndAnd) {
            let r = self.parse_in()?;
            self.node()?;
            e = Expr::Bin(BinOp::And, Box::new(e), Box::new(r));
        }
        Ok(e)
    }

    fn parse_or(&mut self) -> Result<Expr, Err> {
        let mut e = self.parse_and()?;
        while self.eat_op(Op::OrOr) {
            let r = self.parse_and()?;
            self.node()?;
            e = Expr::Bin(BinOp::Or, Box::new(e), Box::new(r));
        }
        Ok(e)
    }

    fn parse_expr(&mut self) -> Result<Expr, Err> {
        let lhs = self.parse_or()?;
        let op = if self.eat_op(Op::Eq) {
            Some(b'=')
        } else if self.eat_op(Op::PlusEq) {
            Some(b'+')
        } else if self.eat_op(Op::MinusEq) {
            Some(b'-')
        } else if self.eat_op(Op::StarEq) {
            Some(b'*')
        } else if self.eat_op(Op::SlashEq) {
            Some(b'/')
        } else if self.eat_op(Op::PercentEq) {
            Some(b'%')
        } else {
            None
        };
        if let Some(op) = op {
            let rhs = self.parse_expr()?;
            self.node()?;
            match lhs {
                Expr::Var(v) => Ok(Expr::AssignVar(v, op, Box::new(rhs))),
                Expr::ArrElem(a, k) => Ok(Expr::AssignArr(a, k, op, Box::new(rhs))),
                Expr::Field(f) => Ok(Expr::AssignField(f, op, Box::new(rhs))),
                _ => Err(Err::Syntax("assignment to non-lvalue")),
            }
        } else {
            Ok(lhs)
        }
    }

    fn parse_block(&mut self) -> Result<Stmt, Err> {
        self.expect_op(Op::LBrace)?;
        let mut stmts: Vec<Stmt> = Vec::new();
        loop {
            self.eat_seps();
            if self.eat_op(Op::RBrace) {
                break;
            }
            if matches!(self.toks.get(self.pos), None | Some(Tok::Eof)) {
                return Err(Err::Syntax("missing }"));
            }
            let s = self.parse_stmt()?;
            stmts.push(s);
            if !matches!(
                self.toks.get(self.pos),
                Some(Tok::Sep) | Some(Tok::Eof) | Some(Tok::Op(Op::RBrace))
            ) {
                return Err(Err::Syntax("syntax error"));
            }
        }
        self.node()?;
        Ok(Stmt::Block(stmts))
    }

    fn parse_stmt(&mut self) -> Result<Stmt, Err> {
        let t = self.peek();
        match t {
            Tok::Op(Op::LBrace) => self.parse_block(),
            Tok::Ident(name) if name == b"if" => {
                self.pos += 1;
                self.expect_op(Op::LParen)?;
                let cond = self.parse_expr()?;
                self.expect_op(Op::RParen)?;
                self.eat_seps();
                let then = self.parse_stmt()?;
                let save = self.pos;
                self.eat_seps();
                let els = if self.peek_ident(b"else") {
                    self.pos += 1;
                    self.eat_seps();
                    Some(Box::new(self.parse_stmt()?))
                } else {
                    self.pos = save;
                    None
                };
                self.node()?;
                Ok(Stmt::If(cond, Box::new(then), els))
            }
            Tok::Ident(name) if name == b"while" => {
                self.pos += 1;
                self.expect_op(Op::LParen)?;
                let cond = self.parse_expr()?;
                self.expect_op(Op::RParen)?;
                self.eat_seps();
                let body = self.parse_stmt()?;
                self.node()?;
                Ok(Stmt::While(cond, Box::new(body)))
            }
            Tok::Ident(name) if name == b"for" => {
                self.pos += 1;
                self.expect_op(Op::LParen)?;
                if let Tok::Ident(var) = self.peek() {
                    let is_in = matches!(
                        self.toks.get(self.pos + 1),
                        Some(Tok::Ident(n)) if n == b"in"
                    );
                    if !is_keyword(&var) && is_in {
                        self.pos += 2;
                        let Tok::Ident(arr) = self.peek() else {
                            return Err(Err::Syntax("syntax error"));
                        };
                        self.pos += 1;
                        self.expect_op(Op::RParen)?;
                        self.eat_seps();
                        let body = self.parse_stmt()?;
                        let vid = self.scalar_id(&var)?;
                        let aid = self.array_id(&arr)?;
                        self.node()?;
                        return Ok(Stmt::ForIn(vid, aid, Box::new(body)));
                    }
                }
                let init = if self.peek_op(Op::RParen)
                    || matches!(self.toks.get(self.pos), Some(Tok::Sep))
                {
                    None
                } else {
                    Some(self.parse_expr()?)
                };
                self.expect_sep()?;
                let cond = if self.peek_op(Op::RParen)
                    || matches!(self.toks.get(self.pos), Some(Tok::Sep))
                {
                    None
                } else {
                    Some(self.parse_expr()?)
                };
                self.expect_sep()?;
                let incr = if self.peek_op(Op::RParen) {
                    None
                } else {
                    Some(self.parse_expr()?)
                };
                self.expect_op(Op::RParen)?;
                self.eat_seps();
                let body = self.parse_stmt()?;
                self.node()?;
                Ok(Stmt::For(init, cond, incr, Box::new(body)))
            }
            Tok::Ident(name) if name == b"print" => {
                self.pos += 1;
                let mut args: Vec<Expr> = Vec::new();
                if !self.at_stmt_end() {
                    loop {
                        args.push(self.parse_expr()?);
                        if self.eat_op(Op::Comma) {
                            self.eat_seps();
                            continue;
                        }
                        break;
                    }
                }
                self.node()?;
                Ok(Stmt::Print(args))
            }
            Tok::Ident(name) if name == b"printf" => {
                self.pos += 1;
                let fmt = self.parse_expr()?;
                let mut args: Vec<Expr> = Vec::new();
                while self.eat_op(Op::Comma) {
                    self.eat_seps();
                    args.push(self.parse_expr()?);
                }
                self.node()?;
                Ok(Stmt::Printf(fmt, args))
            }
            Tok::Ident(name) if name == b"next" => {
                self.pos += 1;
                self.node()?;
                Ok(Stmt::Next)
            }
            Tok::Ident(name) if name == b"exit" => {
                self.pos += 1;
                let arg = if self.starts_expr() {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                self.node()?;
                Ok(Stmt::Exit(arg))
            }
            _ => {
                let e = self.parse_expr()?;
                self.node()?;
                Ok(Stmt::Expr(e))
            }
        }
    }
}

fn parse_program(src: &[u8]) -> Result<Program, Err> {
    let toks = tokenize(src)?;
    let mut p = Parser {
        toks,
        pos: 0,
        names: Vec::new(),
        nscalar: 0,
        narrays: 0,
        regexes: Vec::new(),
        nodes: 0,
    };
    for name in BUILTIN_NAMES {
        let id = p.nscalar;
        p.nscalar += 1;
        p.names.push(NameSlot {
            name: name.to_vec(),
            kind: NameKind::Scalar(id),
        });
    }
    let mut items: Vec<Item> = Vec::new();
    loop {
        p.eat_seps();
        if matches!(p.toks.get(p.pos), None | Some(Tok::Eof)) {
            break;
        }
        let t = p.peek();
        match t {
            Tok::Ident(name) if name == b"BEGIN" => {
                p.pos += 1;
                let blk = p.parse_block()?;
                items.push(Item::Begin(blk));
            }
            Tok::Ident(name) if name == b"END" => {
                p.pos += 1;
                let blk = p.parse_block()?;
                items.push(Item::End(blk));
            }
            Tok::Op(Op::LBrace) => {
                let blk = p.parse_block()?;
                items.push(Item::Rule(None, Some(blk)));
            }
            _ => {
                let pat = p.parse_expr()?;
                let action = if p.peek_op(Op::LBrace) {
                    Some(p.parse_block()?)
                } else {
                    None
                };
                if action.is_none()
                    && !matches!(p.toks.get(p.pos), None | Some(Tok::Sep) | Some(Tok::Eof))
                {
                    return Err(Err::Syntax("syntax error"));
                }
                items.push(Item::Rule(Some(pat), action));
            }
        }
    }
    Ok(Program {
        items,
        nscalar: p.nscalar,
        narrays: p.narrays,
        regexes: p.regexes,
    })
}

#[derive(Clone)]
enum Val {
    Uninit,
    Num(i64),
    Str(Vec<u8>),
}

fn num_to_bytes(n: i64, buf: &mut [u8; 24]) -> usize {
    let mut digits = [0u8; 20];
    let mut d = 0usize;
    let neg = n < 0;
    let mut v: u64 = if neg {
        n.wrapping_neg() as u64
    } else {
        n as u64
    };
    loop {
        digits[d] = b'0' + (v % 10) as u8;
        d += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    let mut len = 0usize;
    if neg {
        buf[0] = b'-';
        len = 1;
    }
    while d > 0 {
        d -= 1;
        buf[len] = digits[d];
        len += 1;
    }
    len
}

fn parse_int_strict(s: &[u8]) -> Option<i64> {
    if s.is_empty() {
        return None;
    }
    let mut i = 0usize;
    let mut neg = false;
    if s[0] == b'+' || s[0] == b'-' {
        neg = s[0] == b'-';
        i = 1;
        if i == s.len() {
            return None;
        }
    }
    let mut mag: u64 = 0;
    while i < s.len() {
        let c = s[i];
        if !c.is_ascii_digit() {
            return None;
        }
        mag = mag.checked_mul(10)?.checked_add((c - b'0') as u64)?;
        i += 1;
    }
    if neg {
        if mag == (i64::MAX as u64) + 1 {
            Some(i64::MIN)
        } else if mag <= i64::MAX as u64 {
            Some(-(mag as i64))
        } else {
            None
        }
    } else if mag <= i64::MAX as u64 {
        Some(mag as i64)
    } else {
        None
    }
}

fn val_num(v: &Val) -> i64 {
    match v {
        Val::Uninit => 0,
        Val::Num(n) => *n,
        Val::Str(s) => parse_int_strict(s).unwrap_or(0),
    }
}

fn val_truth(v: &Val) -> bool {
    match v {
        Val::Uninit => false,
        Val::Num(n) => *n != 0,
        Val::Str(s) => match parse_int_strict(s) {
            Some(n) => n != 0,
            None => !s.is_empty(),
        },
    }
}

fn val_bytes(v: &Val) -> Vec<u8> {
    match v {
        Val::Uninit => Vec::new(),
        Val::Num(n) => {
            let mut b = [0u8; 24];
            let l = num_to_bytes(*n, &mut b);
            b[..l].to_vec()
        }
        Val::Str(s) => s.clone(),
    }
}

fn strict_num(v: &Val) -> Option<i64> {
    match v {
        Val::Uninit => Some(0),
        Val::Num(n) => Some(*n),
        Val::Str(s) => parse_int_strict(s),
    }
}

fn val_cmp(a: &Val, b: &Val) -> Ordering {
    if let (Some(x), Some(y)) = (strict_num(a), strict_num(b)) {
        return x.cmp(&y);
    }
    val_bytes(a).cmp(&val_bytes(b))
}

fn apply_op(op: u8, a: i64, b: i64) -> Result<i64, Err> {
    match op {
        b'+' => Ok(a.wrapping_add(b)),
        b'-' => Ok(a.wrapping_sub(b)),
        b'*' => Ok(a.wrapping_mul(b)),
        b'/' => {
            if b == 0 {
                Err(Err::Runtime("division by zero"))
            } else {
                Ok(a.wrapping_div(b))
            }
        }
        b'%' => {
            if b == 0 {
                Err(Err::Runtime("division by zero"))
            } else {
                Ok(a.wrapping_rem(b))
            }
        }
        _ => Err(Err::Runtime("internal error")),
    }
}

struct Rt<'a> {
    prog: &'a Program,
    vars: Vec<Val>,
    arrays: Vec<Vec<(Vec<u8>, Val)>>,
    record: Vec<u8>,
    fields: Vec<Vec<u8>>,
    exit_code: i64,
    exited: bool,
}

impl<'a> Rt<'a> {
    fn new(prog: &'a Program) -> Rt<'a> {
        let mut vars: Vec<Val> = Vec::new();
        for _ in 0..prog.nscalar {
            vars.push(Val::Uninit);
        }
        vars[V_FS as usize] = Val::Str(b" ".to_vec());
        vars[V_OFS as usize] = Val::Str(b" ".to_vec());
        vars[V_ORS as usize] = Val::Str(b"\n".to_vec());
        vars[V_NR as usize] = Val::Num(0);
        vars[V_NF as usize] = Val::Num(0);
        let mut arrays: Vec<Vec<(Vec<u8>, Val)>> = Vec::new();
        for _ in 0..prog.narrays {
            arrays.push(Vec::new());
        }
        Rt {
            prog,
            vars,
            arrays,
            record: Vec::new(),
            fields: Vec::new(),
            exit_code: 0,
            exited: false,
        }
    }

    fn var_str(&self, id: u16) -> Vec<u8> {
        val_bytes(&self.vars[id as usize])
    }

    fn split_fields(&mut self) -> Result<(), Err> {
        let fs = self.var_str(V_FS);
        let mut fields: Vec<Vec<u8>> = Vec::new();
        if fs == b" " {
            let rec = &self.record;
            let mut i = 0usize;
            while i < rec.len() {
                while i < rec.len() && (rec[i] == b' ' || rec[i] == b'\t') {
                    i += 1;
                }
                if i >= rec.len() {
                    break;
                }
                let start = i;
                while i < rec.len() && rec[i] != b' ' && rec[i] != b'\t' {
                    i += 1;
                }
                if fields.len() >= MAX_FIELDS {
                    return Err(Err::Runtime("too many fields"));
                }
                fields.push(rec[start..i].to_vec());
            }
        } else if fs.len() == 1 {
            let sep = fs[0];
            let rec = &self.record;
            let mut start = 0usize;
            let mut i = 0usize;
            while !rec.is_empty() {
                if i == rec.len() || rec[i] == sep {
                    if fields.len() >= MAX_FIELDS {
                        return Err(Err::Runtime("too many fields"));
                    }
                    fields.push(rec[start..i].to_vec());
                    if i == rec.len() {
                        break;
                    }
                    start = i + 1;
                }
                i += 1;
            }
        } else {
            return Err(Err::Runtime("FS must be one byte"));
        }
        self.fields = fields;
        self.vars[V_NF as usize] = Val::Num(self.fields.len() as i64);
        Ok(())
    }

    fn get_field(&self, idx: i64) -> Result<Val, Err> {
        if idx < 0 {
            return Err(Err::Runtime("bad field"));
        }
        if idx == 0 {
            return Ok(Val::Str(self.record.clone()));
        }
        let i = idx as usize;
        if i <= self.fields.len() {
            Ok(Val::Str(self.fields[i - 1].clone()))
        } else {
            Ok(Val::Str(Vec::new()))
        }
    }

    fn set_field(&mut self, idx: i64, bytes: Vec<u8>) -> Result<(), Err> {
        if idx < 0 {
            return Err(Err::Runtime("bad field"));
        }
        if idx == 0 {
            self.record = bytes;
            return self.split_fields();
        }
        let n = idx as usize;
        if n > MAX_FIELDS {
            return Err(Err::Runtime("too many fields"));
        }
        if bytes.len() > LINE_MAX {
            return Err(Err::Runtime("record too long"));
        }
        while self.fields.len() < n {
            self.fields.push(Vec::new());
        }
        self.fields[n - 1] = bytes;
        let ofs = self.var_str(V_OFS);
        let mut rec: Vec<u8> = Vec::new();
        for (i, f) in self.fields.iter().enumerate() {
            if i > 0 {
                rec.extend_from_slice(&ofs);
            }
            rec.extend_from_slice(f);
            if rec.len() > LINE_MAX {
                return Err(Err::Runtime("record too long"));
            }
        }
        self.record = rec;
        self.vars[V_NF as usize] = Val::Num(self.fields.len() as i64);
        Ok(())
    }

    fn get_arr(&self, a: usize, key: &[u8]) -> Result<Val, Err> {
        if key.len() > KEY_MAX {
            return Err(Err::Runtime("array key too long"));
        }
        for (k, v) in &self.arrays[a] {
            if k.as_slice() == key {
                return Ok(v.clone());
            }
        }
        Ok(Val::Uninit)
    }

    fn set_arr(&mut self, a: usize, key: &[u8], v: Val) -> Result<(), Err> {
        if key.len() > KEY_MAX {
            return Err(Err::Runtime("array key too long"));
        }
        for (k, slot) in &mut self.arrays[a] {
            if k.as_slice() == key {
                *slot = v;
                return Ok(());
            }
        }
        if self.arrays[a].len() >= MAX_ARR_ENTRIES {
            return Err(Err::Runtime("too many array entries"));
        }
        self.arrays[a].push((key.to_vec(), v));
        Ok(())
    }
}

fn eval(rt: &mut Rt, e: &Expr) -> Result<Val, Err> {
    match e {
        Expr::Num(n) => Ok(Val::Num(*n)),
        Expr::Str(s) => Ok(Val::Str(s.clone())),
        Expr::Var(id) => Ok(rt.vars[*id as usize].clone()),
        Expr::Field(inner) => {
            let idx = val_num(&eval(rt, inner)?);
            rt.get_field(idx)
        }
        Expr::ArrElem(a, key) => {
            let k = val_bytes(&eval(rt, key)?);
            rt.get_arr(*a as usize, &k)
        }
        Expr::Regex(idx) => {
            let m = rt.prog.regexes[*idx as usize].is_match(&rt.record);
            Ok(Val::Num(if m { 1 } else { 0 }))
        }
        Expr::Unary(op, inner) => {
            let v = eval(rt, inner)?;
            match op {
                b'!' => Ok(Val::Num(if val_truth(&v) { 0 } else { 1 })),
                b'-' => Ok(Val::Num(val_num(&v).wrapping_neg())),
                b'+' => Ok(Val::Num(val_num(&v))),
                _ => Err(Err::Runtime("internal error")),
            }
        }
        Expr::Bin(BinOp::And, l, r) => {
            let lv = eval(rt, l)?;
            if !val_truth(&lv) {
                return Ok(Val::Num(0));
            }
            let rv = eval(rt, r)?;
            Ok(Val::Num(if val_truth(&rv) { 1 } else { 0 }))
        }
        Expr::Bin(BinOp::Or, l, r) => {
            let lv = eval(rt, l)?;
            if val_truth(&lv) {
                return Ok(Val::Num(1));
            }
            let rv = eval(rt, r)?;
            Ok(Val::Num(if val_truth(&rv) { 1 } else { 0 }))
        }
        Expr::Bin(op, l, r) => {
            let a = eval(rt, l)?;
            let b = eval(rt, r)?;
            match op {
                BinOp::Add => Ok(Val::Num(val_num(&a).wrapping_add(val_num(&b)))),
                BinOp::Sub => Ok(Val::Num(val_num(&a).wrapping_sub(val_num(&b)))),
                BinOp::Mul => Ok(Val::Num(val_num(&a).wrapping_mul(val_num(&b)))),
                BinOp::Div => {
                    let d = val_num(&b);
                    if d == 0 {
                        return Err(Err::Runtime("division by zero"));
                    }
                    Ok(Val::Num(val_num(&a).wrapping_div(d)))
                }
                BinOp::Mod => {
                    let d = val_num(&b);
                    if d == 0 {
                        return Err(Err::Runtime("division by zero"));
                    }
                    Ok(Val::Num(val_num(&a).wrapping_rem(d)))
                }
                BinOp::Shl => Ok(Val::Num(val_num(&a).wrapping_shl(val_num(&b) as u32))),
                BinOp::Shr => Ok(Val::Num(val_num(&a).wrapping_shr(val_num(&b) as u32))),
                BinOp::BitAnd => Ok(Val::Num(val_num(&a) & val_num(&b))),
                BinOp::BitXor => Ok(Val::Num(val_num(&a) ^ val_num(&b))),
                BinOp::BitOr => Ok(Val::Num(val_num(&a) | val_num(&b))),
                BinOp::Eq => Ok(Val::Num(if val_cmp(&a, &b) == Ordering::Equal {
                    1
                } else {
                    0
                })),
                BinOp::Ne => Ok(Val::Num(if val_cmp(&a, &b) != Ordering::Equal {
                    1
                } else {
                    0
                })),
                BinOp::Lt => Ok(Val::Num(if val_cmp(&a, &b) == Ordering::Less {
                    1
                } else {
                    0
                })),
                BinOp::Le => Ok(Val::Num(if val_cmp(&a, &b) != Ordering::Greater {
                    1
                } else {
                    0
                })),
                BinOp::Gt => Ok(Val::Num(if val_cmp(&a, &b) == Ordering::Greater {
                    1
                } else {
                    0
                })),
                BinOp::Ge => Ok(Val::Num(if val_cmp(&a, &b) != Ordering::Less {
                    1
                } else {
                    0
                })),
                BinOp::Concat => {
                    let mut v = val_bytes(&a);
                    v.extend_from_slice(&val_bytes(&b));
                    Ok(Val::Str(v))
                }
                BinOp::And | BinOp::Or => Err(Err::Runtime("internal error")),
            }
        }
        Expr::AssignVar(id, op, rhs) => {
            let rv = eval(rt, rhs)?;
            let newv = if *op == b'=' {
                rv
            } else {
                let cur = rt.vars[*id as usize].clone();
                Val::Num(apply_op(*op, val_num(&cur), val_num(&rv))?)
            };
            rt.vars[*id as usize] = newv.clone();
            Ok(newv)
        }
        Expr::AssignArr(a, key, op, rhs) => {
            let k = val_bytes(&eval(rt, key)?);
            let rv = eval(rt, rhs)?;
            let newv = if *op == b'=' {
                rv
            } else {
                let cur = rt.get_arr(*a as usize, &k)?;
                Val::Num(apply_op(*op, val_num(&cur), val_num(&rv))?)
            };
            rt.set_arr(*a as usize, &k, newv.clone())?;
            Ok(newv)
        }
        Expr::AssignField(fidx, op, rhs) => {
            let idx = val_num(&eval(rt, fidx)?);
            let rv = eval(rt, rhs)?;
            let newv = if *op == b'=' {
                rv
            } else {
                let cur = rt.get_field(idx)?;
                Val::Num(apply_op(*op, val_num(&cur), val_num(&rv))?)
            };
            rt.set_field(idx, val_bytes(&newv))?;
            Ok(newv)
        }
        Expr::IncDecVar(id, delta, prefix) => {
            let cur = val_num(&rt.vars[*id as usize]);
            let nv = cur.wrapping_add(*delta);
            rt.vars[*id as usize] = Val::Num(nv);
            Ok(Val::Num(if *prefix { nv } else { cur }))
        }
        Expr::IncDecArr(a, key, delta, prefix) => {
            let k = val_bytes(&eval(rt, key)?);
            let cur = val_num(&rt.get_arr(*a as usize, &k)?);
            let nv = cur.wrapping_add(*delta);
            rt.set_arr(*a as usize, &k, Val::Num(nv))?;
            Ok(Val::Num(if *prefix { nv } else { cur }))
        }
        Expr::IncDecField(fidx, delta, prefix) => {
            let idx = val_num(&eval(rt, fidx)?);
            let cur = val_num(&rt.get_field(idx)?);
            let nv = cur.wrapping_add(*delta);
            let mut b = [0u8; 24];
            let l = num_to_bytes(nv, &mut b);
            rt.set_field(idx, b[..l].to_vec())?;
            Ok(Val::Num(if *prefix { nv } else { cur }))
        }
        Expr::Match(neg, lhs, re) => {
            let v = eval(rt, lhs)?;
            let b = val_bytes(&v);
            let m = rt.prog.regexes[*re as usize].is_match(&b);
            let res = if *neg { !m } else { m };
            Ok(Val::Num(if res { 1 } else { 0 }))
        }
        Expr::In(key, a) => {
            let k = val_bytes(&eval(rt, key)?);
            if k.len() > KEY_MAX {
                return Err(Err::Runtime("array key too long"));
            }
            let mut found = false;
            for (ek, _) in &rt.arrays[*a as usize] {
                if ek.as_slice() == k.as_slice() {
                    found = true;
                    break;
                }
            }
            Ok(Val::Num(if found { 1 } else { 0 }))
        }
    }
}

enum Flow {
    Normal,
    Next,
    Exit,
}

fn write_val(v: &Val) -> bool {
    match v {
        Val::Uninit => true,
        Val::Str(s) => write_all(STDOUT_FILENO, s),
        Val::Num(n) => {
            let mut b = [0u8; 24];
            let l = num_to_bytes(*n, &mut b);
            write_all(STDOUT_FILENO, &b[..l])
        }
    }
}

fn print_record(rt: &Rt) -> Result<Flow, Err> {
    let ors = rt.var_str(V_ORS);
    if !write_all(STDOUT_FILENO, &rt.record) || !write_all(STDOUT_FILENO, &ors) {
        return Err(Err::Runtime("write error"));
    }
    Ok(Flow::Normal)
}

fn exec(rt: &mut Rt, stmt: &Stmt) -> Result<Flow, Err> {
    match stmt {
        Stmt::Block(list) => {
            for s in list {
                let f = exec(rt, s)?;
                if !matches!(f, Flow::Normal) {
                    return Ok(f);
                }
            }
            Ok(Flow::Normal)
        }
        Stmt::Print(args) => {
            if args.is_empty() {
                return print_record(rt);
            }
            let ofs = rt.var_str(V_OFS);
            let mut first = true;
            for a in args {
                let v = eval(rt, a)?;
                if !first && !write_all(STDOUT_FILENO, &ofs) {
                    return Err(Err::Runtime("write error"));
                }
                first = false;
                if !write_val(&v) {
                    return Err(Err::Runtime("write error"));
                }
            }
            let ors = rt.var_str(V_ORS);
            if !write_all(STDOUT_FILENO, &ors) {
                return Err(Err::Runtime("write error"));
            }
            Ok(Flow::Normal)
        }
        Stmt::Printf(fmt_e, args) => {
            let fv = eval(rt, fmt_e)?;
            let fmt = val_bytes(&fv);
            let mut vals: Vec<Vec<u8>> = Vec::new();
            for a in args {
                let v = eval(rt, a)?;
                vals.push(val_bytes(&v));
            }
            let mut refs: Vec<&[u8]> = Vec::new();
            for v in &vals {
                refs.push(v.as_slice());
            }
            let mut ok = true;
            let res = ulib::printf::format_write(&fmt, &refs, &mut |chunk| {
                if !write_all(STDOUT_FILENO, chunk) {
                    ok = false;
                }
            });
            match res {
                Ok(()) => {
                    if !ok {
                        return Err(Err::Runtime("write error"));
                    }
                }
                Err(ulib::printf::PrintfError::InvalidNumber) => {
                    return Err(Err::Runtime("printf: invalid number"));
                }
                Err(ulib::printf::PrintfError::BadConversion) => {
                    return Err(Err::Runtime("printf: bad conversion"));
                }
            }
            Ok(Flow::Normal)
        }
        Stmt::If(cond, then, els) => {
            let c = eval(rt, cond)?;
            if val_truth(&c) {
                exec(rt, then)
            } else if let Some(e) = els {
                exec(rt, e)
            } else {
                Ok(Flow::Normal)
            }
        }
        Stmt::While(cond, body) => {
            loop {
                let c = eval(rt, cond)?;
                if !val_truth(&c) {
                    break;
                }
                let f = exec(rt, body)?;
                if !matches!(f, Flow::Normal) {
                    return Ok(f);
                }
            }
            Ok(Flow::Normal)
        }
        Stmt::For(init, cond, incr, body) => {
            if let Some(i) = init {
                eval(rt, i)?;
            }
            loop {
                if let Some(c) = cond {
                    let v = eval(rt, c)?;
                    if !val_truth(&v) {
                        break;
                    }
                }
                let f = exec(rt, body)?;
                if !matches!(f, Flow::Normal) {
                    return Ok(f);
                }
                if let Some(i) = incr {
                    eval(rt, i)?;
                }
            }
            Ok(Flow::Normal)
        }
        Stmt::ForIn(var, arr, body) => {
            let mut keys: Vec<Vec<u8>> = Vec::new();
            for (k, _) in &rt.arrays[*arr as usize] {
                keys.push(k.clone());
            }
            for k in keys {
                rt.vars[*var as usize] = Val::Str(k);
                let f = exec(rt, body)?;
                if !matches!(f, Flow::Normal) {
                    return Ok(f);
                }
            }
            Ok(Flow::Normal)
        }
        Stmt::Next => Ok(Flow::Next),
        Stmt::Exit(arg) => {
            if let Some(e) = arg {
                let v = eval(rt, e)?;
                rt.exit_code = val_num(&v);
            } else {
                rt.exit_code = 0;
            }
            rt.exited = true;
            Ok(Flow::Exit)
        }
        Stmt::Expr(e) => {
            eval(rt, e)?;
            Ok(Flow::Normal)
        }
    }
}

struct Input<'a> {
    files: Vec<&'a CStr>,
    idx: usize,
    fd: Option<u64>,
    close: bool,
    name: &'a [u8],
    buf: [u8; 4096],
    pos: usize,
    len: usize,
}

impl<'a> Input<'a> {
    fn new(files: &[&'a CStr]) -> Input<'a> {
        Input {
            files: files.to_vec(),
            idx: 0,
            fd: None,
            close: false,
            name: b"stdin",
            buf: [0; 4096],
            pos: 0,
            len: 0,
        }
    }

    fn open_next(&mut self) -> Result<bool, Err> {
        if self.files.is_empty() {
            if self.idx == 0 {
                self.idx = 1;
                self.fd = Some(STDIN_FILENO);
                self.close = false;
                self.name = b"stdin";
                return Ok(true);
            }
            return Ok(false);
        }
        if self.idx >= self.files.len() {
            return Ok(false);
        }
        let f = self.files[self.idx];
        self.idx += 1;
        if f.to_bytes() == b"-" {
            self.fd = Some(STDIN_FILENO);
            self.close = false;
            self.name = b"stdin";
            return Ok(true);
        }
        let mut st = Stat { size: 0, kind: 0 };
        if stat(f, &mut st) < 0 {
            write_all(STDERR_FILENO, b"awk: ");
            write_all(STDERR_FILENO, f.to_bytes());
            write_all(STDERR_FILENO, b": not found\n");
            return Err(Err::Reported);
        }
        if st.kind == KIND_DIR as u64 {
            write_all(STDERR_FILENO, b"awk: ");
            write_all(STDERR_FILENO, f.to_bytes());
            write_all(STDERR_FILENO, b": is a directory\n");
            return Err(Err::Reported);
        }
        let fd = open_cstr(f, O_RDONLY);
        if fd < 0 {
            write_all(STDERR_FILENO, b"awk: ");
            write_all(STDERR_FILENO, f.to_bytes());
            write_all(STDERR_FILENO, b": cannot open\n");
            return Err(Err::Reported);
        }
        self.fd = Some(fd as u64);
        self.close = true;
        self.name = f.to_bytes();
        self.pos = 0;
        self.len = 0;
        Ok(true)
    }

    fn read_line(&mut self, out: &mut Vec<u8>) -> Result<bool, Err> {
        out.clear();
        loop {
            if self.fd.is_none() && !self.open_next()? {
                return Ok(false);
            }
            if self.pos == self.len {
                let Some(fd) = self.fd else {
                    continue;
                };
                let n = read(fd, &mut self.buf);
                if n < 0 {
                    write_all(STDERR_FILENO, b"awk: ");
                    write_all(STDERR_FILENO, self.name);
                    write_all(STDERR_FILENO, b": read error\n");
                    return Err(Err::Reported);
                }
                if n == 0 {
                    if self.close {
                        close(fd);
                    }
                    self.fd = None;
                    if !out.is_empty() {
                        return Ok(true);
                    }
                    continue;
                }
                self.pos = 0;
                self.len = n as usize;
            }
            let b = self.buf[self.pos];
            self.pos += 1;
            if b == b'\n' {
                return Ok(true);
            }
            if out.len() >= LINE_MAX {
                return Err(Err::Runtime("line too long"));
            }
            out.push(b);
        }
    }
}

fn run(prog: &Program, files: &[&CStr], fs: Option<Vec<u8>>) -> Result<i64, Err> {
    let mut rt = Rt::new(prog);
    if let Some(f) = fs {
        rt.vars[V_FS as usize] = Val::Str(f);
    }
    for item in &prog.items {
        if let Item::Begin(s) = item {
            exec(&mut rt, s)?;
            if rt.exited {
                break;
            }
        }
    }
    let has_main = prog
        .items
        .iter()
        .any(|it| matches!(it, Item::Rule(..) | Item::End(_)));
    if !rt.exited && has_main {
        let mut input = Input::new(files);
        loop {
            if !input.read_line(&mut rt.record)? {
                break;
            }
            rt.split_fields()?;
            let nr = val_num(&rt.vars[V_NR as usize]).wrapping_add(1);
            rt.vars[V_NR as usize] = Val::Num(nr);
            let mut stop = false;
            for item in &prog.items {
                let Item::Rule(pat, action) = item else {
                    continue;
                };
                let matched = match pat {
                    None => true,
                    Some(p) => {
                        let v = eval(&mut rt, p)?;
                        val_truth(&v)
                    }
                };
                if !matched {
                    continue;
                }
                let f = match action {
                    None => print_record(&rt)?,
                    Some(a) => exec(&mut rt, a)?,
                };
                match f {
                    Flow::Normal => {}
                    Flow::Next => break,
                    Flow::Exit => {
                        stop = true;
                        break;
                    }
                }
            }
            if stop {
                break;
            }
        }
    }
    rt.exited = false;
    for item in &prog.items {
        if let Item::End(s) = item {
            exec(&mut rt, s)?;
            if rt.exited {
                break;
            }
        }
    }
    Ok(rt.exit_code)
}

fn usage() -> ! {
    write_all(STDERR_FILENO, b"usage: awk [-F sep] 'program' [file...]\n");
    exit(2)
}

fn fail(msg: &str, code: u64) -> ! {
    write_all(STDERR_FILENO, b"awk: ");
    write_all(STDERR_FILENO, msg.as_bytes());
    write_all(STDERR_FILENO, b"\n");
    exit(code)
}

fn decode_fs(s: &[u8]) -> Option<Vec<u8>> {
    let b = if s == b"\\t" {
        b'\t'
    } else if s == b"\\n" {
        b'\n'
    } else if s.len() == 1 {
        s[0]
    } else {
        return None;
    };
    Some(Vec::from([b]))
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut fs: Option<Vec<u8>> = None;
    let mut program: Option<&CStr> = None;
    let mut files: Vec<&CStr> = Vec::new();
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) };
        let b = a.to_bytes();
        if program.is_none() {
            if b == b"-F" {
                if i + 1 >= argc {
                    usage();
                }
                let v = unsafe { arg(argv, i + 1) }.to_bytes();
                match decode_fs(v) {
                    Some(x) => fs = Some(x),
                    None => fail("-F must be a single byte", 2),
                }
                i += 2;
                continue;
            }
            if b.starts_with(b"-F") && b.len() > 2 {
                match decode_fs(&b[2..]) {
                    Some(x) => fs = Some(x),
                    None => fail("-F must be a single byte", 2),
                }
                i += 1;
                continue;
            }
            if b.len() > 1 && b[0] == b'-' {
                usage();
            }
            program = Some(a);
            i += 1;
            continue;
        }
        files.push(a);
        i += 1;
    }
    let Some(prog_arg) = program else {
        usage();
    };
    let src = prog_arg.to_bytes();
    if src.len() > SCRIPT_MAX {
        fail("program too large", 2);
    }
    let prog = match parse_program(src) {
        Ok(p) => p,
        Err(Err::Syntax(m)) => fail(m, 2),
        Err(Err::Runtime(m)) => fail(m, 1),
        Err(Err::Reported) => exit(1),
    };
    let code = match run(&prog, &files, fs) {
        Ok(c) => c,
        Err(Err::Syntax(m)) => fail(m, 2),
        Err(Err::Runtime(m)) => fail(m, 1),
        Err(Err::Reported) => exit(1),
    };
    exit(code as u64)
}
