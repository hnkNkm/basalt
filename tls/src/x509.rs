//! Minimal DER and X.509 certificate parsing plus server chain verification.
//!
//! Bounds-checked, allocation-free, and panic-free on untrusted input. Trust
//! anchors are matched by exact DER bytes against a caller-supplied anchor
//! list; each non-anchor certificate's signature is verified with RSA
//! PKCS#1/SHA-256/384, RSA-PSS/SHA-256/384 or ECDSA P-256/P-384 with
//! SHA-256/384.

use crate::p256;
use crate::p384;
use crate::rsa;
use crate::sha256::sha256;
use crate::sha512::sha384;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Der,
    Unsupported,
    UnsupportedKey,
    UnsupportedAlg,
    BadSignature,
    NotYetValid,
    Expired,
    Untrusted,
    HostnameMismatch,
    NotCa,
    KeyUsage,
    TooDeep,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let s = match self {
            Error::Der => "malformed DER",
            Error::Unsupported => "unsupported certificate",
            Error::UnsupportedKey => "unsupported public key",
            Error::UnsupportedAlg => "unsupported signature algorithm",
            Error::BadSignature => "bad certificate signature",
            Error::NotYetValid => "certificate not yet valid",
            Error::Expired => "certificate expired",
            Error::Untrusted => "untrusted certificate chain",
            Error::HostnameMismatch => "certificate hostname mismatch",
            Error::NotCa => "issuer is not a CA",
            Error::KeyUsage => "certificate key usage forbids this purpose",
            Error::TooDeep => "certificate chain too deep",
        };
        f.write_str(s)
    }
}

#[derive(Clone, Copy)]
struct Tlv<'a> {
    tag: u8,
    value: &'a [u8],
    raw: &'a [u8],
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn is_empty(&self) -> bool {
        self.pos == self.data.len()
    }

    fn peek_tag(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    fn read_tlv(&mut self) -> Result<Tlv<'a>, Error> {
        let start = self.pos;
        let tag = *self.data.get(self.pos).ok_or(Error::Der)?;
        if tag & 0x1f == 0x1f {
            return Err(Error::Der); // high-tag-number form not needed
        }
        self.pos += 1;
        let l0 = *self.data.get(self.pos).ok_or(Error::Der)?;
        self.pos += 1;
        let len = if l0 < 0x80 {
            l0 as usize
        } else {
            let n = (l0 & 0x7f) as usize;
            if n == 0 || n > 4 {
                return Err(Error::Der); // indefinite or absurd length
            }
            if self.pos + n > self.data.len() {
                return Err(Error::Der);
            }
            if self.data[self.pos] == 0 {
                return Err(Error::Der); // non-minimal length
            }
            let mut v = 0usize;
            for _ in 0..n {
                v = v
                    .checked_mul(256)
                    .and_then(|x| x.checked_add(self.data[self.pos] as usize))
                    .ok_or(Error::Der)?;
                self.pos += 1;
            }
            if v < 0x80 {
                return Err(Error::Der); // non-minimal long form
            }
            v
        };
        let end = self.pos.checked_add(len).ok_or(Error::Der)?;
        if end > self.data.len() {
            return Err(Error::Der);
        }
        let value = &self.data[self.pos..end];
        self.pos = end;
        Ok(Tlv {
            tag,
            value,
            raw: &self.data[start..end],
        })
    }
}

fn expect<'a>(r: &mut Reader<'a>, tag: u8) -> Result<Tlv<'a>, Error> {
    let t = r.read_tlv()?;
    if t.tag != tag {
        return Err(Error::Der);
    }
    Ok(t)
}

fn read_exact_seq<'a>(data: &'a [u8]) -> Result<Tlv<'a>, Error> {
    let mut r = Reader::new(data);
    let t = expect(&mut r, 0x30)?;
    if !r.is_empty() {
        return Err(Error::Der);
    }
    Ok(t)
}

const OID_RSA_ENCRYPTION: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
const OID_SHA256_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];
const OID_SHA384_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0c];
const OID_RSASSA_PSS: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0a];
const OID_MGF1: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x08];
const OID_SHA256: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
const OID_SHA384: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02];
const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const OID_PRIME256V1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const OID_SECP384R1: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22];
const OID_ECDSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
const OID_ECDSA_SHA384: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03];
const OID_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x13];
const OID_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x0f];
const OID_EXT_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x25];
const OID_SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1d, 0x11];
const OID_SERVER_AUTH: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];
const OID_ANY_EKU: &[u8] = &[0x55, 0x1d, 0x25, 0x00];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SigAlg {
    RsaPkcs1Sha256,
    RsaPkcs1Sha384,
    RsaPssSha256,
    RsaPssSha384,
    EcdsaP256Sha256,
    EcdsaP384Sha384,
    Other,
}

fn parse_alg(tlv: Tlv<'_>) -> Result<SigAlg, Error> {
    if tlv.tag != 0x30 {
        return Err(Error::Der);
    }
    let mut r = Reader::new(tlv.value);
    let oid = expect(&mut r, 0x06)?;
    // Parameters are optional; the OID-specific branch parses them below.
    let alg = if oid.value == OID_SHA256_RSA || oid.value == OID_SHA384_RSA {
        if !r.is_empty() {
            let p = r.read_tlv()?;
            if p.tag != 0x05 || !p.value.is_empty() || !r.is_empty() {
                return Err(Error::Der);
            }
        }
        if oid.value == OID_SHA256_RSA {
            SigAlg::RsaPkcs1Sha256
        } else {
            SigAlg::RsaPkcs1Sha384
        }
    } else if oid.value == OID_ECDSA_SHA256 || oid.value == OID_ECDSA_SHA384 {
        if !r.is_empty() {
            return Err(Error::Der);
        }
        if oid.value == OID_ECDSA_SHA256 {
            SigAlg::EcdsaP256Sha256
        } else {
            SigAlg::EcdsaP384Sha384
        }
    } else if oid.value == OID_RSASSA_PSS {
        if r.is_empty() {
            return Ok(SigAlg::Other); // defaults are SHA-1, unsupported
        }
        let params = r.read_tlv()?;
        if params.tag != 0x30 || !r.is_empty() {
            return Err(Error::Der);
        }
        let mut pr = Reader::new(params.value);
        let mut hash_kind: Option<u8> = None;
        let mut mgf_kind: Option<u8> = None;
        let mut salt_len: Option<u8> = None;
        while !pr.is_empty() {
            let field = pr.read_tlv()?;
            match field.tag {
                0xa0 => {
                    let mut fr = Reader::new(field.value);
                    let a = fr.read_tlv()?;
                    if !fr.is_empty() || a.tag != 0x30 {
                        return Err(Error::Der);
                    }
                    let mut ar = Reader::new(a.value);
                    let ho = expect(&mut ar, 0x06)?;
                    let k = if ho.value == OID_SHA256 {
                        1u8
                    } else if ho.value == OID_SHA384 {
                        2u8
                    } else {
                        return Ok(SigAlg::Other);
                    };
                    if !ar.is_empty() {
                        let p = ar.read_tlv()?;
                        if p.tag != 0x05 || !p.value.is_empty() || !ar.is_empty() {
                            return Err(Error::Der);
                        }
                    }
                    hash_kind = Some(k);
                }
                0xa1 => {
                    let mut fr = Reader::new(field.value);
                    let a = fr.read_tlv()?;
                    if !fr.is_empty() || a.tag != 0x30 {
                        return Err(Error::Der);
                    }
                    let mut ar = Reader::new(a.value);
                    let mo = expect(&mut ar, 0x06)?;
                    if mo.value != OID_MGF1 {
                        return Ok(SigAlg::Other);
                    }
                    let hp = ar.read_tlv()?;
                    if hp.tag != 0x30 || !ar.is_empty() {
                        return Err(Error::Der);
                    }
                    let mut hr = Reader::new(hp.value);
                    let ho = expect(&mut hr, 0x06)?;
                    let k = if ho.value == OID_SHA256 {
                        1u8
                    } else if ho.value == OID_SHA384 {
                        2u8
                    } else {
                        return Ok(SigAlg::Other);
                    };
                    if !hr.is_empty() {
                        let p = hr.read_tlv()?;
                        if p.tag != 0x05 || !p.value.is_empty() || !hr.is_empty() {
                            return Err(Error::Der);
                        }
                    }
                    mgf_kind = Some(k);
                }
                0xa2 => {
                    let mut fr = Reader::new(field.value);
                    let i = fr.read_tlv()?;
                    if !fr.is_empty() || i.tag != 0x02 || i.value.len() != 1 {
                        return Err(Error::Der);
                    }
                    salt_len = Some(i.value[0]);
                }
                0xa3 => {
                    let mut fr = Reader::new(field.value);
                    let i = fr.read_tlv()?;
                    if !fr.is_empty() || i.tag != 0x02 || i.value != [1] {
                        return Err(Error::Der);
                    }
                }
                _ => return Err(Error::Der),
            }
        }
        match (hash_kind, mgf_kind, salt_len) {
            (Some(1), Some(1), Some(32)) => SigAlg::RsaPssSha256,
            (Some(2), Some(2), Some(48)) => SigAlg::RsaPssSha384,
            _ => SigAlg::Other,
        }
    } else {
        SigAlg::Other
    };
    Ok(alg)
}

#[derive(Clone, Copy)]
pub enum PublicKey<'a> {
    Rsa {
        modulus: &'a [u8],
        exponent: &'a [u8],
    },
    P256 {
        point: &'a [u8],
    },
    P384 {
        point: &'a [u8],
    },
    Unsupported,
}

#[derive(Clone, Copy)]
pub struct Certificate<'a> {
    pub raw: &'a [u8],
    pub tbs_raw: &'a [u8],
    pub serial: &'a [u8],
    pub issuer: &'a [u8],
    pub subject: &'a [u8],
    pub not_before: i64,
    pub not_after: i64,
    pub spki: PublicKey<'a>,
    pub is_ca: bool,
    pub key_usage: Option<u16>,
    pub eku_present: bool,
    pub eku_server_auth: bool,
    pub eku_any: bool,
    sig_alg: SigAlg,
    sig_value: &'a [u8],
    san_raw: Option<&'a [u8]>,
}

fn der_positive_uint<'a>(t: Tlv<'a>) -> Result<&'a [u8], Error> {
    if t.tag != 0x02 || t.value.is_empty() {
        return Err(Error::Der);
    }
    let v = t.value;
    if v[0] & 0x80 != 0 {
        return Err(Error::Der);
    }
    let stripped = if v.len() > 1 && v[0] == 0 {
        if v[1] & 0x80 == 0 {
            return Err(Error::Der);
        }
        &v[1..]
    } else {
        v
    };
    if stripped.is_empty() || stripped.len() > 512 {
        return Err(Error::Der);
    }
    Ok(stripped)
}

fn parse_spki(tlv: Tlv<'_>) -> Result<PublicKey<'_>, Error> {
    if tlv.tag != 0x30 {
        return Err(Error::Der);
    }
    let mut r = Reader::new(tlv.value);
    let alg = expect(&mut r, 0x30)?;
    let bits = expect(&mut r, 0x03)?;
    if !r.is_empty() || bits.value.is_empty() || bits.value[0] != 0 {
        return Err(Error::Der);
    }
    let mut ar = Reader::new(alg.value);
    let oid = expect(&mut ar, 0x06)?;
    let key = if oid.value == OID_RSA_ENCRYPTION {
        if !ar.is_empty() {
            let p = ar.read_tlv()?;
            if p.tag != 0x05 || !p.value.is_empty() || !ar.is_empty() {
                return Err(Error::Der);
            }
        }
        let inner = read_exact_seq(&bits.value[1..])?;
        let mut kr = Reader::new(inner.value);
        let n = der_positive_uint(kr.read_tlv()?)?;
        let e = der_positive_uint(kr.read_tlv()?)?;
        if !kr.is_empty() {
            return Err(Error::Der);
        }
        PublicKey::Rsa {
            modulus: n,
            exponent: e,
        }
    } else if oid.value == OID_EC_PUBLIC_KEY {
        let p = ar.read_tlv()?;
        if p.tag != 0x06 || !ar.is_empty() {
            return Ok(PublicKey::Unsupported);
        }
        let point = &bits.value[1..];
        if p.value == OID_PRIME256V1 {
            if point.len() != 65 || point[0] != 0x04 || !p256::validate_point(point) {
                return Err(Error::UnsupportedKey);
            }
            PublicKey::P256 { point }
        } else if p.value == OID_SECP384R1 {
            if point.len() != 97 || point[0] != 0x04 || !p384::validate_point(point) {
                return Err(Error::UnsupportedKey);
            }
            PublicKey::P384 { point }
        } else {
            PublicKey::Unsupported
        }
    } else {
        PublicKey::Unsupported
    };
    Ok(key)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn parse_time(t: Tlv<'_>) -> Result<i64, Error> {
    let v = t.value;
    let digit = |i: usize| -> Result<i64, Error> {
        let c = *v.get(i).ok_or(Error::Der)?;
        if !c.is_ascii_digit() {
            return Err(Error::Der);
        }
        Ok((c - b'0') as i64)
    };
    let two = |i: usize| -> Result<i64, Error> { Ok(digit(i)? * 10 + digit(i + 1)?) };
    let (year, base) = if t.tag == 0x17 {
        if v.len() != 13 || v[12] != b'Z' {
            return Err(Error::Der);
        }
        let yy = two(0)?;
        (if yy >= 50 { 1900 + yy } else { 2000 + yy }, 2)
    } else if t.tag == 0x18 {
        if v.len() != 15 || v[14] != b'Z' {
            return Err(Error::Der);
        }
        let y = two(0)? * 100 + two(2)?;
        (y, 4)
    } else {
        return Err(Error::Der);
    };
    let mon = two(base)?;
    let day = two(base + 2)?;
    let hour = two(base + 4)?;
    let min = two(base + 6)?;
    let sec = two(base + 8)?;
    if !(1..=12).contains(&mon) || hour > 23 || min > 59 || sec > 59 {
        return Err(Error::Der);
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let dim = match mon {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => return Err(Error::Der),
    };
    if day < 1 || day > dim {
        return Err(Error::Der);
    }
    let days = days_from_civil(year, mon, day);
    days.checked_mul(86400)
        .and_then(|x| x.checked_add(hour * 3600 + min * 60 + sec))
        .ok_or(Error::Der)
}

fn bitstring_get(bits: &[u8], idx: usize) -> Result<bool, Error> {
    if bits.is_empty() {
        return Err(Error::Der);
    }
    let unused = bits[0];
    if unused > 7 {
        return Err(Error::Der);
    }
    let data = &bits[1..];
    if unused > 0 {
        if data.is_empty() {
            return Err(Error::Der);
        }
        let mask = (1u8 << unused) - 1;
        if data[data.len() - 1] & mask != 0 {
            return Err(Error::Der);
        }
    }
    if idx >= data.len() * 8 {
        return Ok(false);
    }
    Ok(data[idx / 8] & (0x80 >> (idx % 8)) != 0)
}

fn parse_basic_constraints(v: &[u8]) -> Result<bool, Error> {
    let seq = read_exact_seq(v)?;
    let mut r = Reader::new(seq.value);
    let mut is_ca = false;
    if r.peek_tag() == Some(0x01) {
        let b = r.read_tlv()?;
        if b.value.len() != 1 || (b.value[0] != 0 && b.value[0] != 0xff) {
            return Err(Error::Der);
        }
        is_ca = b.value[0] != 0;
    }
    if r.peek_tag() == Some(0x02) {
        let len = r.read_tlv()?;
        if len.value.is_empty() || len.value[0] & 0x80 != 0 {
            return Err(Error::Der);
        }
    }
    if !r.is_empty() {
        return Err(Error::Der);
    }
    Ok(is_ca)
}

fn parse_key_usage(v: &[u8]) -> Result<u16, Error> {
    let mut r = Reader::new(v);
    let b = expect(&mut r, 0x03)?;
    if !r.is_empty() {
        return Err(Error::Der);
    }
    let mut flags = 0u16;
    for i in 0..9 {
        if bitstring_get(b.value, i)? {
            flags |= 1 << i;
        }
    }
    Ok(flags)
}

fn parse_eku(v: &[u8]) -> Result<(bool, bool), Error> {
    let seq = read_exact_seq(v)?;
    let mut r = Reader::new(seq.value);
    let mut server = false;
    let mut any = false;
    while !r.is_empty() {
        let o = expect(&mut r, 0x06)?;
        if o.value == OID_SERVER_AUTH {
            server = true;
        } else if o.value == OID_ANY_EKU {
            any = true;
        }
    }
    Ok((server, any))
}

struct ExtInfo<'a> {
    is_ca: bool,
    key_usage: Option<u16>,
    eku_present: bool,
    eku_server_auth: bool,
    eku_any: bool,
    san: Option<&'a [u8]>,
}

fn parse_extensions(tlv: Tlv<'_>) -> Result<ExtInfo<'_>, Error> {
    if tlv.tag != 0xa3 {
        return Err(Error::Der);
    }
    let seq = read_exact_seq(tlv.value)?;
    let mut info = ExtInfo {
        is_ca: false,
        key_usage: None,
        eku_present: false,
        eku_server_auth: false,
        eku_any: false,
        san: None,
    };
    let mut r = Reader::new(seq.value);
    while !r.is_empty() {
        let ext = expect(&mut r, 0x30)?;
        let mut er = Reader::new(ext.value);
        let oid = expect(&mut er, 0x06)?;
        let mut critical = false;
        if er.peek_tag() == Some(0x01) {
            let b = er.read_tlv()?;
            if b.value.len() != 1 || (b.value[0] != 0 && b.value[0] != 0xff) {
                return Err(Error::Der);
            }
            critical = b.value[0] != 0;
        }
        let val = expect(&mut er, 0x04)?;
        if !er.is_empty() {
            return Err(Error::Der);
        }
        match oid.value {
            OID_BASIC_CONSTRAINTS => info.is_ca = parse_basic_constraints(val.value)?,
            OID_KEY_USAGE => info.key_usage = Some(parse_key_usage(val.value)?),
            OID_EXT_KEY_USAGE => {
                let (s, a) = parse_eku(val.value)?;
                info.eku_present = true;
                info.eku_server_auth = s;
                info.eku_any = a;
            }
            OID_SUBJECT_ALT_NAME => {
                // Validate the GeneralNames SEQUENCE envelope now; keep the
                // whole DER bytes so hostname matching can re-read it.
                let seq = read_exact_seq(val.value)?;
                info.san = Some(seq.raw);
            }
            _ => {
                if critical {
                    return Err(Error::Unsupported);
                }
            }
        }
    }
    Ok(info)
}

pub fn parse_certificate<'a>(der: &'a [u8]) -> Result<Certificate<'a>, Error> {
    let mut outer = Reader::new(der);
    let top = expect(&mut outer, 0x30)?;
    if !outer.is_empty() {
        return Err(Error::Der);
    }
    let mut r = Reader::new(top.value);
    let tbs = expect(&mut r, 0x30)?;
    let sig_alg_tlv = expect(&mut r, 0x30)?;
    let sig_bits = expect(&mut r, 0x03)?;
    if !r.is_empty() || sig_bits.value.is_empty() || sig_bits.value[0] != 0 {
        return Err(Error::Der);
    }
    let sig_alg = parse_alg(sig_alg_tlv)?;
    let sig_value = &sig_bits.value[1..];

    let mut tr = Reader::new(tbs.value);
    if tr.peek_tag() == Some(0xa0) {
        let ver = tr.read_tlv()?;
        let mut vr = Reader::new(ver.value);
        let v = expect(&mut vr, 0x02)?;
        if !vr.is_empty() || v.value.len() != 1 || v.value[0] > 2 {
            return Err(Error::Der);
        }
    }
    let serial_tlv = tr.read_tlv()?;
    let serial = der_positive_uint(serial_tlv)?;
    let inner_alg = expect(&mut tr, 0x30)?;
    let _ = parse_alg(inner_alg)?;
    let issuer = expect(&mut tr, 0x30)?;
    let validity = expect(&mut tr, 0x30)?;
    let mut vr = Reader::new(validity.value);
    let nb = parse_time(vr.read_tlv()?)?;
    let na = parse_time(vr.read_tlv()?)?;
    if !vr.is_empty() || nb > na {
        return Err(Error::Der);
    }
    let subject = expect(&mut tr, 0x30)?;
    let spki = parse_spki(tr.read_tlv()?)?;

    let mut ext = ExtInfo {
        is_ca: false,
        key_usage: None,
        eku_present: false,
        eku_server_auth: false,
        eku_any: false,
        san: None,
    };
    let mut seen_ext = false;
    while !tr.is_empty() {
        let t = tr.read_tlv()?;
        match t.tag {
            0x81 | 0x82 => {} // issuer/subject unique IDs
            0xa3 => {
                if seen_ext {
                    return Err(Error::Der);
                }
                seen_ext = true;
                ext = parse_extensions(t)?;
            }
            _ => return Err(Error::Der),
        }
    }

    Ok(Certificate {
        raw: der,
        tbs_raw: tbs.raw,
        serial,
        issuer: issuer.raw,
        subject: subject.raw,
        not_before: nb,
        not_after: na,
        spki,
        is_ca: ext.is_ca,
        key_usage: ext.key_usage,
        eku_present: ext.eku_present,
        eku_server_auth: ext.eku_server_auth,
        eku_any: ext.eku_any,
        sig_alg,
        sig_value,
        san_raw: ext.san,
    })
}

fn verify_signature(issuer: &Certificate<'_>, subject: &Certificate<'_>) -> bool {
    match (subject.sig_alg, issuer.spki) {
        (SigAlg::RsaPkcs1Sha256, PublicKey::Rsa { modulus, exponent }) => {
            let digest = sha256(subject.tbs_raw);
            rsa::verify_pkcs1_sha256_digest(modulus, exponent, &digest, subject.sig_value)
        }
        (SigAlg::RsaPkcs1Sha384, PublicKey::Rsa { modulus, exponent }) => {
            let digest = sha384(subject.tbs_raw);
            rsa::verify_pkcs1_sha384_digest(modulus, exponent, &digest, subject.sig_value)
        }
        (SigAlg::RsaPssSha256, PublicKey::Rsa { modulus, exponent }) => {
            let digest = sha256(subject.tbs_raw);
            rsa::verify_pss_sha256_digest(modulus, exponent, &digest, subject.sig_value)
        }
        (SigAlg::RsaPssSha384, PublicKey::Rsa { modulus, exponent }) => {
            let digest = sha384(subject.tbs_raw);
            rsa::verify_pss_sha384_digest(modulus, exponent, &digest, subject.sig_value)
        }
        (SigAlg::EcdsaP256Sha256, PublicKey::P256 { point }) => {
            let digest = sha256(subject.tbs_raw);
            p256::verify_digest_sha256(point, &digest, subject.sig_value)
        }
        (SigAlg::EcdsaP256Sha256, PublicKey::P384 { point }) => {
            let digest = sha256(subject.tbs_raw);
            p384::verify_digest_sha256(point, &digest, subject.sig_value)
        }
        (SigAlg::EcdsaP384Sha384, PublicKey::P256 { point }) => {
            let digest = sha384(subject.tbs_raw);
            p256::verify_digest_sha384(point, &digest, subject.sig_value)
        }
        (SigAlg::EcdsaP384Sha384, PublicKey::P384 { point }) => {
            let digest = sha384(subject.tbs_raw);
            p384::verify_digest_sha384(point, &digest, subject.sig_value)
        }
        _ => false,
    }
}

fn valid_at(cert: &Certificate<'_>, now_unix: i64) -> Result<(), Error> {
    if now_unix < cert.not_before {
        Err(Error::NotYetValid)
    } else if now_unix > cert.not_after {
        Err(Error::Expired)
    } else {
        Ok(())
    }
}

fn ca_allowed(cert: &Certificate<'_>) -> bool {
    if !cert.is_ca {
        return false;
    }
    if let Some(ku) = cert.key_usage {
        if ku & (1 << 5) == 0 {
            return false;
        }
    }
    if cert.eku_present && !(cert.eku_server_auth || cert.eku_any) {
        return false;
    }
    true
}

fn leaf_allowed(cert: &Certificate<'_>) -> Result<(), Error> {
    if let Some(ku) = cert.key_usage {
        if ku & 1 == 0 {
            return Err(Error::KeyUsage);
        }
    }
    if cert.eku_present && !(cert.eku_server_auth || cert.eku_any) {
        return Err(Error::KeyUsage);
    }
    Ok(())
}

fn eq_ascii_ci(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    for i in 0..a.len() {
        let x = a[i];
        let y = b[i];
        if x == 0 || y == 0 || x >= 0x80 || y >= 0x80 {
            return false;
        }
        let lx = if x.is_ascii_uppercase() { x + 32 } else { x };
        let ly = if y.is_ascii_uppercase() { y + 32 } else { y };
        if lx != ly {
            return false;
        }
    }
    true
}

fn parse_ipv4(host: &[u8]) -> Option<[u8; 4]> {
    let mut parts = [0u8; 4];
    let mut idx = 0usize;
    let mut i = 0usize;
    let mut digits = 0usize;
    let mut val = 0u32;
    while i <= host.len() {
        if i == host.len() || host[i] == b'.' {
            if digits == 0 || idx >= 4 || val > 255 {
                return None;
            }
            parts[idx] = val as u8;
            idx += 1;
            val = 0;
            digits = 0;
        } else {
            let c = host[i];
            if !c.is_ascii_digit() || digits >= 3 {
                return None;
            }
            val = val * 10 + (c - b'0') as u32;
            digits += 1;
        }
        i += 1;
    }
    if idx == 4 {
        Some(parts)
    } else {
        None
    }
}

fn dns_matches(pattern: &[u8], host: &[u8]) -> bool {
    if pattern.is_empty() || host.is_empty() {
        return false;
    }
    if pattern.starts_with(b"*.") {
        let suffix = &pattern[2..];
        if suffix.is_empty() || suffix.contains(&b'*') || !suffix.contains(&b'.') {
            return false;
        }
        if host.len() <= suffix.len() || !eq_ascii_ci(&host[host.len() - suffix.len()..], suffix) {
            return false;
        }
        let rem = &host[..host.len() - suffix.len()];
        if rem.len() < 2 || rem[rem.len() - 1] != b'.' {
            return false;
        }
        let label = &rem[..rem.len() - 1];
        !label.is_empty() && !label.contains(&b'.')
    } else {
        !pattern.contains(&b'*') && eq_ascii_ci(pattern, host)
    }
}

fn hostname_matches(cert: &Certificate<'_>, host: &[u8]) -> Result<bool, Error> {
    if host.is_empty() || host.contains(&0) {
        return Ok(false);
    }
    let Some(san) = cert.san_raw else {
        return Ok(false);
    };
    let seq = read_exact_seq(san)?;
    let mut r = Reader::new(seq.value);
    let ip = parse_ipv4(host);
    let mut matched = false;
    while !r.is_empty() {
        let gn = r.read_tlv()?;
        if gn.tag == 0x87 && gn.value.len() == 4 {
            if let Some(want) = ip {
                if gn.value == want {
                    matched = true;
                }
            }
        } else if gn.tag == 0x82 && ip.is_none() && dns_matches(gn.value, host) {
            matched = true;
        }
    }
    Ok(matched)
}

fn find_anchor<'a>(anchors: &[&'a [u8]], cert_raw: &[u8]) -> Option<&'a [u8]> {
    anchors.iter().copied().find(|&a| a == cert_raw)
}

/// Verify a server certificate chain (leaf first, intermediate certificates in
/// any order afterwards) against exact-DER trust anchors.
///
/// Checks validity at `now_unix`, CA basicConstraints/keyUsage for issuers,
/// leaf keyUsage/EKU, signatures, issuer==subject raw DER names, and the leaf
/// hostname (SAN dNSName with leftmost single-label wildcard, or SAN iPAddress
/// for an IPv4 literal). No CN fallback.
pub fn verify_server_chain(
    chain: &[&[u8]],
    trust_anchors: &[&[u8]],
    host: &[u8],
    now_unix: i64,
) -> Result<(), Error> {
    if chain.is_empty() {
        return Err(Error::Der);
    }
    if chain.len() > 6 {
        return Err(Error::TooDeep);
    }
    let leaf = parse_certificate(chain[0])?;
    valid_at(&leaf, now_unix)?;
    leaf_allowed(&leaf)?;
    if !hostname_matches(&leaf, host)? {
        return Err(Error::HostnameMismatch);
    }

    // Parse chain[1..] lazily while walking; keep parsed copies in a small
    // array so unordered intermediates can be searched repeatedly.
    let mut intermediates: [Option<Certificate<'_>>; 5] = [None; 5];
    for i in 1..chain.len() {
        intermediates[i - 1] = Some(parse_certificate(chain[i])?);
    }
    let mut used = [false; 5];
    let mut current = leaf;
    for _depth in 0..6 {
        // A certificate that is itself an exact trust anchor terminates the
        // chain, provided it is a valid CA.
        if find_anchor(trust_anchors, current.raw).is_some() {
            if !ca_allowed(&current) {
                return Err(Error::NotCa);
            }
            valid_at(&current, now_unix)?;
            return Ok(());
        }
        // 1. Direct issuer in the anchor set.
        let mut issued_by_anchor = false;
        let mut anchor_err: Option<Error> = None;
        for &a in trust_anchors {
            let Ok(anchor) = parse_certificate(a) else {
                continue;
            };
            if anchor.subject != current.issuer {
                continue;
            }
            if !ca_allowed(&anchor) {
                anchor_err = Some(Error::NotCa);
                continue;
            }
            if valid_at(&anchor, now_unix).is_err() {
                anchor_err = Some(valid_at(&anchor, now_unix).unwrap_err());
                continue;
            }
            if verify_signature(&anchor, &current) {
                issued_by_anchor = true;
                break;
            }
        }
        if issued_by_anchor {
            return Ok(());
        }
        if let Some(e) = anchor_err {
            // Remember validity/CA errors only if no path succeeds.
            let _ = e;
        }
        // 2. Next intermediate matching the issuer name.
        let mut next: Option<usize> = None;
        let mut signature_err = false;
        let mut validity_err: Option<Error> = None;
        for i in 0..intermediates.len() {
            if used[i] {
                continue;
            }
            let Some(cand) = intermediates[i] else {
                continue;
            };
            if cand.subject != current.issuer {
                continue;
            }
            if verify_signature(&cand, &current) {
                if !ca_allowed(&cand) {
                    validity_err = Some(Error::NotCa);
                    continue;
                }
                match valid_at(&cand, now_unix) {
                    Ok(()) => {
                        next = Some(i);
                        break;
                    }
                    Err(e) => {
                        validity_err = Some(e);
                        continue;
                    }
                }
            } else {
                signature_err = true;
            }
        }
        if let Some(i) = next {
            used[i] = true;
            current = intermediates[i].unwrap();
            continue;
        }
        let _ = signature_err;
        if let Some(e) = validity_err {
            return Err(e);
        }
        if let Some(e) = anchor_err {
            return Err(e);
        }
        return Err(Error::Untrusted);
    }
    Err(Error::TooDeep)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_893_456_000; // 2030-01-01T00:00:00Z

    const RSA_CA: &[u8] = include_bytes!("testdata/rsa_ca.der");
    const RSA_LEAF: &[u8] = include_bytes!("testdata/rsa_leaf.der");
    const EC_CA: &[u8] = include_bytes!("testdata/ec_ca.der");
    const EC_LEAF: &[u8] = include_bytes!("testdata/ec_leaf.der");
    const WRONG_LEAF: &[u8] = include_bytes!("testdata/wrong_leaf.der");
    const EXPIRED_LEAF: &[u8] = include_bytes!("testdata/expired_leaf.der");
    const SELF_LEAF: &[u8] = include_bytes!("testdata/self_leaf.der");
    const INTER: &[u8] = include_bytes!("testdata/inter.der");
    const INTER_LEAF: &[u8] = include_bytes!("testdata/inter_leaf.der");
    const INTER_B: &[u8] = include_bytes!("testdata/interB.der");
    const INTER_B_LEAF: &[u8] = include_bytes!("testdata/interB_leaf.der");

    #[test]
    fn parses_rsa_and_ec_certificates() {
        let c = parse_certificate(RSA_LEAF).unwrap();
        assert!(matches!(c.spki, PublicKey::Rsa { .. }));
        assert!(!c.is_ca);
        assert_eq!(c.key_usage, Some(1 | 4)); // digitalSignature | keyEncipherment
        assert!(c.eku_present && c.eku_server_auth);
        assert!(c.san_raw.is_some());
        assert!(c.not_before > 0 && c.not_after > c.not_before);

        let c = parse_certificate(EC_LEAF).unwrap();
        assert!(matches!(c.spki, PublicKey::P256 { .. }));
        let c = parse_certificate(RSA_CA).unwrap();
        assert!(c.is_ca);
    }

    #[test]
    fn valid_rsa_and_ec_chains() {
        assert_eq!(
            verify_server_chain(&[RSA_LEAF], &[RSA_CA], b"fake.test", NOW),
            Ok(())
        );
        assert_eq!(
            verify_server_chain(&[RSA_LEAF], &[RSA_CA], b"FAKE.TEST", NOW),
            Ok(())
        );
        assert_eq!(
            verify_server_chain(&[RSA_LEAF], &[RSA_CA], b"sub.wild.test", NOW),
            Ok(())
        );
        assert_eq!(
            verify_server_chain(&[RSA_LEAF], &[RSA_CA], b"10.0.2.2", NOW),
            Ok(())
        );
        assert_eq!(
            verify_server_chain(&[RSA_LEAF], &[RSA_CA], b"127.0.0.1", NOW),
            Ok(())
        );
        assert_eq!(
            verify_server_chain(&[EC_LEAF], &[EC_CA], b"fake.test", NOW),
            Ok(())
        );
    }

    #[test]
    fn rejects_wrong_hostname_and_wildcards() {
        for host in [
            &b"example.test"[..],
            &b"a.b.wild.test"[..],
            &b"wild.test"[..],
            &b"10.0.2.3"[..],
            &b""[..],
            &b"fake.test\0"[..],
        ] {
            assert_eq!(
                verify_server_chain(&[RSA_LEAF], &[RSA_CA], host, NOW),
                Err(Error::HostnameMismatch),
                "host {:?}",
                host
            );
        }
        assert_eq!(
            verify_server_chain(&[WRONG_LEAF], &[RSA_CA], b"fake.test", NOW),
            Err(Error::HostnameMismatch)
        );
        assert_eq!(
            verify_server_chain(&[WRONG_LEAF], &[RSA_CA], b"other.test", NOW),
            Ok(())
        );
    }

    #[test]
    fn validity_window_checks() {
        assert_eq!(
            verify_server_chain(&[EXPIRED_LEAF], &[RSA_CA], b"fake.test", NOW),
            Err(Error::Expired)
        );
        // Valid certificate but tested before its notBefore.
        assert_eq!(
            verify_server_chain(&[RSA_LEAF], &[RSA_CA], b"fake.test", 0),
            Err(Error::NotYetValid)
        );
    }

    #[test]
    fn untrusted_and_bad_signature_rejected() {
        assert_eq!(
            verify_server_chain(&[SELF_LEAF], &[RSA_CA], b"fake.test", NOW),
            Err(Error::Untrusted)
        );
        assert_eq!(
            verify_server_chain(&[RSA_LEAF], &[EC_CA], b"fake.test", NOW),
            Err(Error::Untrusted)
        );
        let mut bad = RSA_LEAF.to_vec();
        let n = bad.len();
        bad[n - 2] ^= 1; // inside the signature value
        assert_eq!(
            verify_server_chain(&[&bad], &[RSA_CA], b"fake.test", NOW),
            Err(Error::Untrusted)
        );
    }

    #[test]
    fn builds_chain_through_intermediate() {
        assert_eq!(
            verify_server_chain(&[INTER_LEAF, INTER], &[RSA_CA], b"fake.test", NOW),
            Ok(())
        );
        // Trusting the intermediate directly (exact anchor) also works.
        assert_eq!(
            verify_server_chain(&[INTER_LEAF], &[INTER], b"fake.test", NOW),
            Ok(())
        );
        // Missing intermediate fails.
        assert_eq!(
            verify_server_chain(&[INTER_LEAF], &[RSA_CA], b"fake.test", NOW),
            Err(Error::Untrusted)
        );
        // Two intermediates supplied out of order are still assembled.
        assert_eq!(
            verify_server_chain(
                &[INTER_B_LEAF, INTER_B, INTER],
                &[RSA_CA],
                b"fake.test",
                NOW
            ),
            Ok(())
        );
        assert_eq!(
            verify_server_chain(
                &[INTER_B_LEAF, INTER, INTER_B],
                &[RSA_CA],
                b"fake.test",
                NOW
            ),
            Ok(())
        );
        // Missing one of the two intermediates fails.
        assert_eq!(
            verify_server_chain(&[INTER_B_LEAF, INTER_B], &[RSA_CA], b"fake.test", NOW),
            Err(Error::Untrusted)
        );
    }

    #[test]
    fn time_parsing_utc_and_generalized() {
        // UTCTime: 2030-01-01T00:00:00Z == NOW.
        let utc = parse_time(Tlv {
            tag: 0x17,
            value: b"300101000000Z",
            raw: &[],
        })
        .unwrap();
        assert_eq!(utc, NOW);
        // GeneralizedTime: 2055-06-15T12:34:56Z.
        let gt = parse_time(Tlv {
            tag: 0x18,
            value: b"20550615123456Z",
            raw: &[],
        })
        .unwrap();
        assert_eq!(gt, 2_696_675_696);
        // Leap day 2024 valid, 2100 not.
        assert!(parse_time(Tlv {
            tag: 0x17,
            value: b"240229000000Z",
            raw: &[],
        })
        .is_ok());
        assert!(parse_time(Tlv {
            tag: 0x18,
            value: b"21000229000000Z",
            raw: &[],
        })
        .is_err());
        for bad in [
            &b"300101000000"[..],
            &b"300101000000+"[..],
            &b"301301000000Z"[..],
        ] {
            assert!(parse_time(Tlv {
                tag: 0x17,
                value: bad,
                raw: &[],
            })
            .is_err());
        }
    }

    #[test]
    fn embedded_roots_parse() {
        assert!(crate::roots::ROOTS.len() >= 8);
        for (i, der) in crate::roots::ROOTS.iter().enumerate() {
            let c = parse_certificate(der).unwrap_or_else(|e| panic!("root {} failed: {:?}", i, e));
            assert!(c.is_ca, "root {} is not a CA", i);
            assert!(
                matches!(
                    c.spki,
                    PublicKey::Rsa { .. } | PublicKey::P256 { .. } | PublicKey::P384 { .. }
                ),
                "root {} key",
                i
            );
        }
    }

    #[test]
    fn malformed_der_is_rejected_without_panic() {
        for bad in [
            &[][..],
            &[0x30][..],
            &[0x30, 0x80][..],
            &[0x30, 0x84, 0xff, 0xff, 0xff, 0xff][..],
            &[0x30, 0x03, 0x02, 0x01][..],
            &RSA_LEAF[..RSA_LEAF.len() - 1],
            &RSA_LEAF[..10],
        ] {
            assert!(parse_certificate(bad).is_err());
        }
        let mut trailing = RSA_LEAF.to_vec();
        trailing.push(0);
        assert!(parse_certificate(&trailing).is_err());

        // Deeply nested / absurd length tags should terminate quickly.
        let mut fuzz = [0u8; 64];
        fuzz.fill(0x30);
        let _ = parse_certificate(&fuzz);
        // Truncations at every prefix must not panic.
        for n in 0..RSA_LEAF.len() {
            let _ = parse_certificate(&RSA_LEAF[..n]);
        }
    }
    #[test]
    fn valid_p384_and_rsa_sha384_chains() {
        let now = 1_893_456_000i64; // 2030-01-01
        let ca = include_bytes!("testdata/p384_ca.der");
        let leaf = include_bytes!("testdata/p384_leaf.der");
        let wrong = include_bytes!("testdata/p384_wrong_leaf.der");
        let expired = include_bytes!("testdata/p384_expired_leaf.der");
        let inter = include_bytes!("testdata/p384_inter.der");
        let inter_leaf = include_bytes!("testdata/p384_inter_leaf.der");
        let p384_c = parse_certificate(leaf).unwrap();
        assert!(matches!(p384_c.spki, PublicKey::P384 { .. }));
        let r = verify_server_chain(&[leaf], &[ca], b"fake.test", now);
        assert!(r.is_ok(), "p384 chain: {:?}", r);
        assert!(verify_server_chain(&[leaf], &[ca], b"10.0.2.2", now).is_ok());
        assert_eq!(
            verify_server_chain(&[leaf], &[ca], b"other.test", now),
            Err(Error::HostnameMismatch)
        );
        assert_eq!(
            verify_server_chain(&[wrong], &[ca], b"fake.test", now),
            Err(Error::HostnameMismatch)
        );
        assert_eq!(
            verify_server_chain(&[expired], &[ca], b"fake.test", now),
            Err(Error::Expired)
        );
        assert_eq!(
            verify_server_chain(&[leaf], &[], b"fake.test", now),
            Err(Error::Untrusted)
        );
        assert!(verify_server_chain(&[inter_leaf, inter], &[ca], b"fake.test", now).is_ok());
        assert!(verify_server_chain(&[inter_leaf], &[inter], b"fake.test", now).is_ok());

        let rsa_ca = include_bytes!("testdata/rsa_ca.der");
        let rsa_sha384 = include_bytes!("testdata/rsa_sha384_leaf.der");
        let rsa_pss_sha384 = include_bytes!("testdata/rsa_pss_sha384_leaf.der");
        assert!(verify_server_chain(&[rsa_sha384], &[rsa_ca], b"fake.test", now).is_ok());
        assert!(verify_server_chain(&[rsa_pss_sha384], &[rsa_ca], b"fake.test", now).is_ok());
        assert_eq!(
            verify_server_chain(&[rsa_pss_sha384], &[rsa_ca], b"wrong.test", now),
            Err(Error::HostnameMismatch)
        );
    }
}
