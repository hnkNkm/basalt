//! Shared shell-style arithmetic: the recursive-descent i64 evaluator used
//! by the shell's `$((...))` and by `expr.elf` (the same operator set,
//! precedence and wrapping semantics). Consumers `#[path]`-include this
//! module and provide the variable resolution through [`ArithCtx`]: the
//! shell resolves `$?`/`$#`/`$N`/shell variables, `expr` resolves nothing
//! (a bare name is an error there).
//!
//! Semantics (shared with the shell): all arithmetic is wrapping 64-bit
//! signed; `/` and `%` by zero are errors; shift counts are masked to 6 bits
//! (Rust's `wrapping_shl`/`shr`); `&&`/`||` yield 0/1.

/// Variable/special resolution for one arithmetic token. `Ok(None)` = unset
/// (treated as 0 by the shell, an error by `expr` when a name is required).
pub trait ArithCtx {
    /// Resolve a NAME token (`[A-Za-z_][A-Za-z0-9_]*`).
    fn var(&mut self, name: &[u8]) -> Result<Option<i64>, &'static str>;
    /// Resolve a `$X` special (`?`, `#` or a digit).
    fn special(&mut self, sigil: u8) -> Result<i64, &'static str> {
        let _ = sigil;
        Err("arithmetic: syntax error\n")
    }
    /// The maximum name length this context accepts.
    const NAME_MAX: usize;
}

pub struct Arith<'a, C: ArithCtx> {
    s: &'a [u8],
    i: usize,
    ctx: C,
}

impl<'a, C: ArithCtx> Arith<'a, C> {
    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\r' | b'\n') {
            self.i += 1;
        }
    }

    pub fn parse(mut self) -> Result<i64, &'static str> {
        self.ws();
        if self.i >= self.s.len() {
            return Err("arithmetic: syntax error\n");
        }
        let v = self.parse_or()?;
        self.ws();
        if self.i != self.s.len() {
            return Err("arithmetic: syntax error\n");
        }
        Ok(v)
    }

    fn parse_or(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_and()?;
        loop {
            self.ws();
            if self.i + 1 < self.s.len() && self.s[self.i] == b'|' && self.s[self.i + 1] == b'|' {
                self.i += 2;
                let r = self.parse_and()?;
                v = if v != 0 || r != 0 { 1 } else { 0 };
            } else {
                break;
            }
        }
        Ok(v)
    }

    fn parse_and(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_bit_or()?;
        loop {
            self.ws();
            if self.i + 1 < self.s.len() && self.s[self.i] == b'&' && self.s[self.i + 1] == b'&' {
                self.i += 2;
                let r = self.parse_bit_or()?;
                v = if v != 0 && r != 0 { 1 } else { 0 };
            } else {
                break;
            }
        }
        Ok(v)
    }

    fn parse_bit_or(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_bit_xor()?;
        loop {
            self.ws();
            if self.i < self.s.len()
                && self.s[self.i] == b'|'
                && self.s[self.i + 1..].first() != Some(&b'|')
            {
                self.i += 1;
                let r = self.parse_bit_xor()?;
                v |= r;
            } else {
                break;
            }
        }
        Ok(v)
    }

    fn parse_bit_xor(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_bit_and()?;
        loop {
            self.ws();
            if self.i < self.s.len() && self.s[self.i] == b'^' {
                self.i += 1;
                let r = self.parse_bit_and()?;
                v ^= r;
            } else {
                break;
            }
        }
        Ok(v)
    }

    fn parse_bit_and(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_equality()?;
        loop {
            self.ws();
            if self.i < self.s.len()
                && self.s[self.i] == b'&'
                && self.s[self.i + 1..].first() != Some(&b'&')
            {
                self.i += 1;
                let r = self.parse_equality()?;
                v &= r;
            } else {
                break;
            }
        }
        Ok(v)
    }

    fn parse_equality(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_relational()?;
        loop {
            self.ws();
            if self.i + 1 < self.s.len() && self.s[self.i] == b'=' && self.s[self.i + 1] == b'=' {
                self.i += 2;
                let r = self.parse_relational()?;
                v = if v == r { 1 } else { 0 };
            } else if self.i + 1 < self.s.len()
                && self.s[self.i] == b'!'
                && self.s[self.i + 1] == b'='
            {
                self.i += 2;
                let r = self.parse_relational()?;
                v = if v != r { 1 } else { 0 };
            } else {
                break;
            }
        }
        Ok(v)
    }

    fn parse_relational(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_shift()?;
        loop {
            self.ws();
            if self.i < self.s.len()
                && self.s[self.i] == b'<'
                && self.s[self.i + 1..].first() != Some(&b'<')
            {
                self.i += 1;
                let r = self.parse_shift()?;
                v = if v < r { 1 } else { 0 };
            } else if self.i < self.s.len()
                && self.s[self.i] == b'>'
                && self.s[self.i + 1..].first() != Some(&b'>')
            {
                self.i += 1;
                let r = self.parse_shift()?;
                v = if v > r { 1 } else { 0 };
            } else if self.i + 1 < self.s.len()
                && self.s[self.i] == b'<'
                && self.s[self.i + 1] == b'='
            {
                self.i += 2;
                let r = self.parse_shift()?;
                v = if v <= r { 1 } else { 0 };
            } else if self.i + 1 < self.s.len()
                && self.s[self.i] == b'>'
                && self.s[self.i + 1] == b'='
            {
                self.i += 2;
                let r = self.parse_shift()?;
                v = if v >= r { 1 } else { 0 };
            } else {
                break;
            }
        }
        Ok(v)
    }

    fn parse_shift(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_add()?;
        loop {
            self.ws();
            if self.i + 1 < self.s.len() && self.s[self.i] == b'<' && self.s[self.i + 1] == b'<' {
                self.i += 2;
                let r = self.parse_add()?;
                v = v.wrapping_shl(r as u32);
            } else if self.i + 1 < self.s.len()
                && self.s[self.i] == b'>'
                && self.s[self.i + 1] == b'>'
            {
                self.i += 2;
                let r = self.parse_add()?;
                v = v.wrapping_shr(r as u32);
            } else {
                break;
            }
        }
        Ok(v)
    }

    fn parse_add(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_mul()?;
        loop {
            self.ws();
            if self.i < self.s.len() && self.s[self.i] == b'+' {
                self.i += 1;
                let r = self.parse_mul()?;
                v = v.wrapping_add(r);
            } else if self.i < self.s.len() && self.s[self.i] == b'-' {
                self.i += 1;
                let r = self.parse_mul()?;
                v = v.wrapping_sub(r);
            } else {
                break;
            }
        }
        Ok(v)
    }

    fn parse_mul(&mut self) -> Result<i64, &'static str> {
        let mut v = self.parse_unary()?;
        loop {
            self.ws();
            if self.i < self.s.len() && self.s[self.i] == b'*' {
                self.i += 1;
                let r = self.parse_unary()?;
                v = v.wrapping_mul(r);
            } else if self.i < self.s.len() && self.s[self.i] == b'/' {
                self.i += 1;
                let r = self.parse_unary()?;
                if r == 0 {
                    return Err("arithmetic: division by zero\n");
                }
                v = v.wrapping_div(r);
            } else if self.i < self.s.len() && self.s[self.i] == b'%' {
                self.i += 1;
                let r = self.parse_unary()?;
                if r == 0 {
                    return Err("arithmetic: division by zero\n");
                }
                v = v.wrapping_rem(r);
            } else {
                break;
            }
        }
        Ok(v)
    }

    fn parse_unary(&mut self) -> Result<i64, &'static str> {
        self.ws();
        if self.i < self.s.len() && self.s[self.i] == b'+' {
            self.i += 1;
            return self.parse_unary();
        }
        if self.i < self.s.len() && self.s[self.i] == b'-' {
            self.i += 1;
            return Ok(self.parse_unary()?.wrapping_neg());
        }
        if self.i < self.s.len() && self.s[self.i] == b'!' {
            self.i += 1;
            return Ok(if self.parse_unary()? == 0 { 1 } else { 0 });
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<i64, &'static str> {
        self.ws();
        if self.i >= self.s.len() {
            return Err("arithmetic: syntax error\n");
        }
        let b = self.s[self.i];
        if b == b'(' {
            self.i += 1;
            let v = self.parse_or()?;
            self.ws();
            if self.i >= self.s.len() || self.s[self.i] != b')' {
                return Err("arithmetic: syntax error\n");
            }
            self.i += 1;
            return Ok(v);
        }
        if b.is_ascii_digit() {
            let mut v: u64 = 0;
            while self.i < self.s.len() && self.s[self.i].is_ascii_digit() {
                v = v
                    .wrapping_mul(10)
                    .wrapping_add((self.s[self.i] - b'0') as u64);
                self.i += 1;
            }
            return Ok(v as i64);
        }
        if b == b'$' {
            // `$?`/`$#`/`$1`.. go to the context; `$NAME` (the historical
            // shell form) falls through to the plain-name scan below, which
            // starts at the byte AFTER the `$` (the old behavior).
            self.i += 1;
            if self.i >= self.s.len() {
                return Err("arithmetic: syntax error\n");
            }
            let sigil = self.s[self.i];
            if sigil == b'?' || sigil == b'#' || sigil.is_ascii_digit() {
                self.i += 1;
                return self.ctx.special(sigil);
            }
            // Fall through: the name scan reads from the current index
            // (`$x` behaves like `x`).
        }
        if self.i < self.s.len() {
            let nb = self.s[self.i];
            if nb.is_ascii_alphabetic() || nb == b'_' {
                let start = self.i;
                while self.i < self.s.len()
                    && (self.s[self.i].is_ascii_alphanumeric() || self.s[self.i] == b'_')
                {
                    self.i += 1;
                }
                let name = &self.s[start..self.i];
                if name.len() > C::NAME_MAX {
                    return Err("arithmetic: variable name too long\n");
                }
                return match self.ctx.var(name)? {
                    Some(v) => Ok(v),
                    None => Ok(0),
                };
            }
        }
        Err("arithmetic: syntax error\n")
    }
}

/// Evaluate `expr` with the caller's context.
pub fn eval_with<C: ArithCtx>(expr: &[u8], ctx: C) -> Result<i64, &'static str> {
    Arith { s: expr, i: 0, ctx }.parse()
}
