//! UCUM for the units labs print: parse, map printed spellings to UCUM, dimensions, conversion
//! (`normalize/_units.py`).
//!
//! A deliberately small UCUM subset (ingestion.md 8.3): the atoms and prefixes that appear on lab
//! reports, products and quotients, integer exponents, `10*N` factors and `{annotations}`. Every
//! unit becomes (factor to base units, dimension vector). Base units: g, m, s, mol, plus four
//! dimensions UCUM treats as arbitrary and we never cross: [IU], [arb'U], eq, [pH], and [HPF]. The
//! charge C, UCUM's own base unit, exists only so a received siemens code (`uS`) keeps its meaning.
//!
//! Traps this module exists to hold:
//! * `[IU]` and `U` are different things (U is µmol/min, an enzyme activity) and never convert.
//! * `eq` is kept apart from `mol`; only an analyte's valence converts mEq to mmol.
//! * Mass <-> substance needs the analyte's molar mass (molar table), never a guess.
//! * `%` <-> `mmol/mol` for HbA1c is the NGSP/IFCC master equation, not a factor of 10.

use std::sync::LazyLock;

use num_bigint::BigInt;
use num_rational::BigRational;
use num_traits::{One, Zero};
use regex::Regex;
use unicode_normalization::UnicodeNormalization;

pub const BASES: [&str; 10] = ["g", "m", "s", "mol", "IU", "ARB", "EQ", "PH", "HPF", "C"];
pub type Dims = [i32; 10];
pub const ZERO: Dims = [0; 10];

const G: usize = 0;
const M: usize = 1;
const S: usize = 2;
const MOL: usize = 3;
const IU: usize = 4;
const ARB: usize = 5;
const EQ: usize = 6;
const PH: usize = 7;
const HPF: usize = 8;
const CHARGE: usize = 9;

/// `_dim(**exps)`.
pub const fn dim(pairs: &[(usize, i32)]) -> Dims {
    let mut d = ZERO;
    let mut i = 0;
    while i < pairs.len() {
        d[pairs[i].0] = pairs[i].1;
        i += 1;
    }
    d
}

pub const D_MASS_CONC: Dims = dim(&[(G, 1), (M, -3)]);
pub const D_SUBST_CONC: Dims = dim(&[(MOL, 1), (M, -3)]);
pub const D_EQ_CONC: Dims = dim(&[(EQ, 1), (M, -3)]);
pub const D_IU_CONC: Dims = dim(&[(IU, 1), (M, -3)]);
pub const D_ARB_CONC: Dims = dim(&[(ARB, 1), (M, -3)]);
pub const D_CAT_CONC: Dims = dim(&[(MOL, 1), (S, -1), (M, -3)]);
pub const D_NUM_CONC: Dims = dim(&[(M, -3)]);
pub const D_MASS_PER_MOL: Dims = dim(&[(G, 1), (MOL, -1)]);
pub const D_MASS: Dims = dim(&[(G, 1)]);
pub const D_VOL: Dims = dim(&[(M, 3)]);
pub const D_VOL_RATE: Dims = dim(&[(M, 3), (S, -1)]);
pub const D_OSMOL: Dims = dim(&[(MOL, 1), (G, -1)]);
pub const D_PRESSURE: Dims = dim(&[(G, 1), (M, -1), (S, -2)]);
pub const D_PH: Dims = dim(&[(PH, 1)]);
pub const D_TIME: Dims = dim(&[(S, 1)]);
pub const D_SPEED: Dims = dim(&[(M, 1), (S, -1)]);
pub const D_PER_HPF: Dims = dim(&[(HPF, -1)]);
pub const D_MASS_RATE: Dims = dim(&[(G, 1), (S, -1)]);

fn ratio(n: i64, d: i64) -> BigRational {
    BigRational::new(BigInt::from(n), BigInt::from(d))
}

fn int(n: i64) -> BigRational {
    BigRational::from_integer(BigInt::from(n))
}

/// canonical atom -> (factor to base, dimension, prefixable)
fn atom_def(atom: &str) -> Option<(BigRational, Dims, bool)> {
    Some(match atom {
        "g" => (int(1), D_MASS, true),
        "m" => (int(1), dim(&[(M, 1)]), true),
        "L" => (ratio(1, 1000), D_VOL, true),
        "l" => (ratio(1, 1000), D_VOL, true), // UCUM defines both spellings of the litre
        "s" => (int(1), D_TIME, true),
        "min" => (int(60), D_TIME, false),
        "h" => (int(3600), D_TIME, false),
        "d" => (int(86400), D_TIME, false),
        "mol" => (int(1), dim(&[(MOL, 1)]), true),
        "kat" => (int(1), dim(&[(MOL, 1), (S, -1)]), true),
        "U" => (ratio(1, 60_000_000), dim(&[(MOL, 1), (S, -1)]), true), // 1 U = 1 µmol/min
        "[IU]" => (int(1), dim(&[(IU, 1)]), true),
        "[arb'U]" => (int(1), dim(&[(ARB, 1)]), true),
        "eq" => (int(1), dim(&[(EQ, 1)]), true),
        "osm" => (int(1), dim(&[(MOL, 1)]), true),
        "[pH]" => (int(1), D_PH, false),
        "[HPF]" => (int(1), dim(&[(HPF, 1)]), false),
        "%" => (ratio(1, 100), ZERO, false),
        "mm[Hg]" => (ratio(133322387415, 1000000), D_PRESSURE, false),
        // siemens, C2.s/(kg.m2): a conductance, never a time (upper case S, not s)
        "S" => (ratio(1, 1000), dim(&[(G, -1), (M, -2), (S, 1), (CHARGE, 2)]), true),
        _ => return None,
    })
}

fn prefix(c: char) -> Option<BigRational> {
    let p = |e: u32| BigRational::new(BigInt::one(), BigInt::from(10u8).pow(e));
    Some(match c {
        'k' => int(1000),
        'd' => p(1),
        'c' => p(2),
        'm' => p(3),
        'u' => p(6),
        'n' => p(9),
        'p' => p(12),
        'f' => p(15),
        _ => return None,
    })
}

/// Lower-case spellings seen on reports -> canonical atom. Tried whole first, then prefix + atom.
fn atom_lc(word: &str) -> Option<&'static str> {
    Some(match word {
        "g" | "gr" => "g",
        "m" => "m",
        "l" => "L",
        "s" | "seg" | "sec" | "sg" => "s",
        "min" => "min",
        "h" | "hr" | "hrs" | "hora" => "h",
        "d" | "dia" | "day" => "d",
        "mol" => "mol",
        "kat" => "kat",
        "u" => "U",
        "iu" | "ui" | "ie" | "[iu]" => "[IU]",
        "[arb'u]" => "[arb'U]",
        "eq" => "eq",
        "osm" => "osm",
        "[ph]" => "[pH]",
        "[hpf]" | "hpf" | "campo" => "[HPF]",
        "%" => "%",
        "mmhg" | "mm[hg]" => "mm[Hg]",
        _ => return None,
    })
}

/// `_PREFIXABLE_LC`: a spelling of a prefixable atom, at most 4 characters.
fn prefixable_lc(word: &str) -> Option<&'static str> {
    let atom = atom_lc(word)?;
    let (_, _, prefixable) = atom_def(atom)?;
    (prefixable && word.chars().count() <= 4).then_some(atom)
}

/// Whole printed spellings the grammar cannot read. French labs print cell counts as G/L (giga,
/// 10^9) and T/L (tera, 10^12); lower case g/L is grams, so these are read before lower-casing.
fn cased(s: &str) -> Option<&'static str> {
    Some(match s {
        "G/L" | "G/l" | "Giga/L" | "Giga/l" => "10*9/L",
        "T/L" | "T/l" | "Tera/L" | "Tera/l" => "10*12/L",
        _ => return None,
    })
}

fn synonym(low: &str) -> Option<&'static str> {
    Some(match low {
        "mg%" | "mg/100ml" => "mg/dL",
        "g%" | "gm/dl" => "g/dL",
        "miles/ul" | "mil/ul" | "x1000/ul" | "k/ul" | "thou/ul" => "10*3/uL",
        "mill/ul" | "millones/ul" | "m/ul" => "10*6/uL",
        // Some US labs spell the multiplier out. Short scale: `bil` is 10^9 and `tril` is 10^12 (a
        // Spanish `billón` is 10^12). Micro written `mc` and an exponent in parentheses are read by
        // to_ucum and TEN_POWER, so `Thous/mcL` and `x10(3)/uL` need no arm of their own.
        "thous/ul" | "thousand/ul" => "10*3/uL",
        "million/ul" => "10*6/uL",
        "bil/l" => "10*9/L",
        "tril/l" => "10*12/L",
        "cel/ul" | "cél/ul" | "celulas/ul" | "células/ul" | "cells/ul" => "/uL",
        "/mm3" | "cel/mm3" => "/mm3",
        "/campo" | "cel/campo" | "xcampo" | "porcampo" | "/hpf" | "/cga" => "/[HPF]",
        "mm/1ah" | "mm/1ªh" | "mm/1h" | "mm/1ahora" | "mm/1ªhora" | "mm/hr" | "mm/hora" => "mm/h",
        "%oftotalhgb" => "%", // HbA1c as some US labs print it: the NGSP percentage
        "ratio" | "indice" | "índice" => "{ratio}",
        "inr" => "{INR}",
        "ph" | "unidadesdeph" => "[pH]",
        "g/24h" | "g/24horas" => "g/(24.h)",
        "mg/24h" | "mg/24horas" => "mg/(24.h)",
        "l/24h" => "L/(24.h)",
        "ml/24h" => "mL/(24.h)",
        _ => return None,
    })
}

// All invocations use fixed patterns defined in this module.
macro_rules! re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pat).expect("static regex"));
    };
}

// A power of ten needs an explicit exponent marker or parentheses (`x10(3)`); a superscript exponent
// becomes `^` first.
re!(
    TEN_POWER,
    r"^(?:x|\*)?10(?:(?:\^|e|\*|exp)(\d{1,2})|\((\d{1,2})\))/(.+)$"
);
// `10` then plain digits that are not zeros: a literal count (`103`) or an exponent whose superscript
// was lost (`10³` read as `103`). The two differ by orders of magnitude, so the unit is unreadable.
re!(LOST_EXPONENT, r"^(?:x|\*)?10[1-9]\d?/");
re!(SUPERSCRIPT_POWER, r"10\s*([⁰¹²³⁴⁵⁶⁷⁸⁹]+)");
re!(PER_AREA, r"/1[.,]73(?:m2|m\^2|sqm|msq)?$");
// A per-creatinine suffix (`mg/g creat`, `mg/g de creatinina`), read on the unfolded text so that
// whitespace still tells a word from a garbled cell: a bare `creat` or `crea` needs whitespace before
// it (`mg/dLdecreat` stays unread), and only creatinine spellings count (`mg/dL creative` stays
// unread). A method note after the suffix (`mg/g creat (calc)`) is kept in group 1 for `method_note`.
re!(
    CREAT_SUFFIX,
    r"(?i)(?:\s+(?:de\s*)?(?:creat|crea)|(?:\s+de)?\s*creatinin[ae]?)\.?(\s*\(\s*(?:calc\.?|calculated|calculad[oa]|berechnet|calcul[eé])\s*\))?\s*$"
);
// A note after the unit that says how the value was obtained, on the folded unit (no whitespace):
// `mg/dL(calc)`. Only the parenthesised form: parentheses inside a unit (`g/(24.h)`) never end this way.
re!(
    METHOD_NOTE,
    r"(?i)\((?:calc\.?|calculated|calculad[oa]|berechnet|calcul[eé])\)$"
);
re!(
    TOKEN,
    r"\{[^}]*\}|mm\[Hg\]|[kdcmunpf]?\[[^\]]*\]|\d+\*[-+]?\d+|[A-Za-z%']+|[-+]?\d+|[./()]"
);
re!(INTEGER, r"^[-+]?\d+$");
re!(ATOM_PRINTED, r"^(\d+)?([a-z%'\[\]]+?)(-?\d)?$");
re!(WHITESPACE, r"\s+");

fn superscript(c: char) -> char {
    match c {
        '⁰' => '0',
        '¹' => '1',
        '²' => '2',
        '³' => '3',
        '⁴' => '4',
        '⁵' => '5',
        '⁶' => '6',
        '⁷' => '7',
        '⁸' => '8',
        '⁹' => '9',
        '⁻' => '-',
        c => c,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Unit {
    pub ucum: String,
    /// Multiply a value in this unit to get base units.
    pub factor: BigRational,
    pub dims: Dims,
}

impl Unit {
    pub fn dimensionless(&self) -> bool {
        self.dims == ZERO
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitError(pub String);

impl std::fmt::Display for UnitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnitError {}

/// Python's `repr` of a str, for messages.
pub(crate) fn py_repr(s: &str) -> String {
    crate::text::py_repr(s)
}

// ------------------------------------------------------------------ strict UCUM ----

fn pow(f: &BigRational, exp: i64) -> BigRational {
    let e = i32::try_from(exp).unwrap_or(i32::MAX);
    num_traits::Pow::pow(f, e)
}

/// The largest exponent a unit may carry, on an atom (`m3`) or a factor (`10*12`): a received unit
/// like `10*999999999` would otherwise compute a rational of a billion digits.
const MAX_EXPONENT: i64 = 100;
/// The deepest parenthesis nesting a unit may carry: each level is one recursive call.
const MAX_DEPTH: usize = 32;

fn exponent(exp: i64, tok: &str, code: &str) -> Result<i64, UnitError> {
    if exp.unsigned_abs() > MAX_EXPONENT.unsigned_abs() {
        return Err(UnitError(format!(
            "exponent {exp} of {} too large in {}",
            py_repr(tok),
            py_repr(code)
        )));
    }
    Ok(exp)
}

struct Parser<'a> {
    code: &'a str,
    tokens: Vec<&'a str>,
    pos: usize,
    depth: usize,
    /// Every atom of a UCUM code; false is the subset `to_ucum` keeps a printed unit to.
    coded: bool,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a str> {
        self.tokens.get(self.pos).copied()
    }

    fn term(&mut self) -> Result<(BigRational, Dims), UnitError> {
        let mut f = BigRational::one();
        let mut d = ZERO;
        let mut op = ".";
        if self.peek() == Some("/") {
            op = "/";
            self.pos += 1;
        }
        while let Some(t) = self.peek()
            && t != ")"
        {
            let (cf, cd) = self.component()?;
            if op == "." {
                f *= cf;
                for i in 0..d.len() {
                    d[i] += cd[i];
                }
            } else {
                if cf.is_zero() {
                    return Err(UnitError(format!("division by zero in {}", py_repr(self.code))));
                }
                f /= cf;
                for i in 0..d.len() {
                    d[i] -= cd[i];
                }
            }
            match self.peek() {
                Some(t @ ("." | "/")) => {
                    op = if t == "." { "." } else { "/" };
                    self.pos += 1;
                }
                Some(t) if t != ")" => {
                    return Err(UnitError(format!(
                        "unexpected {} in {}",
                        py_repr(t),
                        py_repr(self.code)
                    )));
                }
                _ => {}
            }
        }
        Ok((f, d))
    }

    fn component(&mut self) -> Result<(BigRational, Dims), UnitError> {
        let Some(tok) = self.peek() else {
            return Err(UnitError(format!("cannot read UCUM {}", py_repr(self.code))));
        };
        self.pos += 1;
        if tok == "(" {
            self.depth += 1;
            if self.depth > MAX_DEPTH {
                return Err(UnitError(format!(
                    "parentheses nested too deep in {}",
                    py_repr(self.code)
                )));
            }
            let (f, d) = self.term()?;
            self.depth -= 1;
            if self.peek() != Some(")") {
                return Err(UnitError(format!("unbalanced parentheses in {}", py_repr(self.code))));
            }
            self.pos += 1;
            return Ok((f, d));
        }
        if tok.starts_with('{') {
            return Ok((BigRational::one(), ZERO));
        }
        if let Some((base, exp)) = tok.split_once('*') {
            let base: BigInt = base.parse().map_err(|_| UnitError(format!("bad factor {tok}")))?;
            let exp: i64 = exp.parse().map_err(|_| UnitError(format!("bad factor {tok}")))?;
            if base.is_zero() && exp < 0 {
                return Err(UnitError(format!("bad factor {tok}")));
            }
            let exp = exponent(exp, tok, self.code)?;
            return Ok((pow(&BigRational::from_integer(base), exp), ZERO));
        }
        if INTEGER.is_match(tok) {
            let n: BigInt = tok
                .trim_start_matches('+')
                .parse()
                .map_err(|_| UnitError(format!("bad number {tok}")))?;
            return Ok((BigRational::from_integer(n), ZERO));
        }
        let mut exp: i64 = 1;
        if let Some(next) = self.peek()
            && INTEGER.is_match(next)
        {
            exp = next
                .trim_start_matches('+')
                .parse()
                .map_err(|_| UnitError(format!("bad exponent {next}")))?;
            self.pos += 1;
        }
        let exp = exponent(exp, tok, self.code)?;
        let (f, d) = atom(tok, self.code, self.coded)?;
        if self.peek().is_some_and(|t| t.starts_with('{')) {
            self.pos += 1; // an annotation glued to the atom: mg{FEU}
        }
        let e = i32::try_from(exp).map_err(|_| UnitError(format!("bad exponent {exp}")))?;
        let mut out = ZERO;
        for i in 0..d.len() {
            out[i] = d[i].saturating_mul(e);
        }
        Ok((pow(&f, exp), out))
    }
}

/// The atoms only a received code may use. On a printed report an upper-case `S` is seconds (`12.5 S`)
/// and a lower-case `l` is read by `from_printed`, so `to_ucum` never sees them as siemens or litre.
fn coded_only(atom: &str) -> bool {
    matches!(atom, "S" | "l")
}

fn atom(tok: &str, code: &str, coded: bool) -> Result<(BigRational, Dims), UnitError> {
    let known = |a: &str| atom_def(a).filter(|_| coded || !coded_only(a));
    if let Some((f, d, _)) = known(tok) {
        return Ok((f, d));
    }
    let mut chars = tok.chars();
    if let Some(first) = chars.next()
        && let Some(p) = prefix(first)
        && let Some((f, d, true)) = known(chars.as_str())
    {
        return Ok((p * f, d));
    }
    Err(UnitError(format!("unknown unit {} in {}", py_repr(tok), py_repr(code))))
}

/// True when `code` parses as strict UCUM (never via display synonyms).
pub fn is_strict_ucum(code: &str) -> bool {
    parse_ucum(code).is_ok()
}

/// Parse a UCUM code from our subset. Annotations count as 1.
pub fn parse_ucum(code: &str) -> Result<Unit, UnitError> {
    parse(code, true)
}

fn parse(code: &str, coded: bool) -> Result<Unit, UnitError> {
    let tokens: Vec<&str> = TOKEN.find_iter(code).map(|m| m.as_str()).collect();
    if tokens.concat() != code {
        return Err(UnitError(format!("cannot read UCUM {}", py_repr(code))));
    }
    let mut p = Parser {
        code,
        tokens,
        pos: 0,
        depth: 0,
        coded,
    };
    let (f, d) = p.term()?;
    if let Some(t) = p.peek() {
        return Err(UnitError(format!("unexpected {} in {}", py_repr(t), py_repr(code))));
    }
    Ok(Unit {
        ucum: code.to_string(),
        factor: f,
        dims: d,
    })
}

pub fn dims_of(ucum: Option<&str>) -> Option<Dims> {
    match ucum {
        None | Some("") => None,
        Some(u) => parse_ucum(u).ok().map(|u| u.dims),
    }
}

pub fn dims_name(dims: Option<Dims>) -> String {
    let Some(dims) = dims else {
        return "unknown".into();
    };
    let parts: Vec<String> = BASES
        .iter()
        .zip(dims)
        .filter(|(_, e)| *e != 0)
        .map(|(b, e)| if e != 1 { format!("{b}^{e}") } else { b.to_string() })
        .collect();
    if parts.is_empty() { "1".into() } else { parts.join(".") }
}

// -------------------------------------------------------------- printed -> UCUM ----

pub fn fold_unit(printed: &str) -> String {
    // `10³` is a power: keep it as `10^3` before superscripts fold into plain digits (`103`). Fold
    // every other character first, so a full-width `１０³` or a spaced `10 ³` keeps its power too.
    let printed: String = printed
        .chars()
        .map(|c| match superscript(c) {
            d if d != c => c.to_string(),
            _ => std::iter::once(c).nfkc().collect(),
        })
        .collect();
    let printed = SUPERSCRIPT_POWER.replace_all(&printed, |m: &regex::Captures<'_>| {
        format!("10^{}", m[1].chars().map(superscript).collect::<String>())
    });
    let s: String = printed.chars().map(superscript).collect::<String>().nfkc().collect();
    let s = s.replace(['µ', 'μ'], "u").replace('×', "x").replace(['−', '–'], "-");
    let s = if s.contains('/') {
        CREAT_SUFFIX.replace(&s, "$1").into_owned()
    } else {
        s
    };
    WHITESPACE.replace_all(&s, "").into_owned()
}

pub use ownhealth_core::text::is_absent_unit;

/// Parse a unit string via [`read_code`] (strict UCUM first, preserving exact UCUM spellings like
/// `m/uL` and normalizing lowercase `l` to `L`, falling back to display synonyms only when the
/// parser rejects it).
fn parsed_unit(s: &str) -> Option<Unit> {
    read_code(s).and_then(|u| parse_ucum(&u).ok())
}

/// The scale rule for reference ranges: true when a value in `value_unit` reads on the scale of a
/// range read in `range_unit`. That holds when neither prints a unit, when both print the same unit,
/// or when one converts to the other by a factor of exactly 1 (`/uL` and `/mm3`). A unit on one side
/// only, or a unit we cannot read, is another scale. A range never judges a value on another scale.
pub fn same_scale(range_unit: Option<&str>, value_unit: Option<&str>) -> bool {
    match (range_unit, value_unit) {
        _ if is_absent_unit(range_unit) && is_absent_unit(value_unit) => true,
        _ if is_absent_unit(range_unit) || is_absent_unit(value_unit) => false,
        (Some(r), Some(v)) if fold_unit(r) == fold_unit(v) => true,
        (Some(r), Some(v)) => match (parsed_unit(r), parsed_unit(v)) {
            (Some(x), Some(y)) => x.dims == y.dims && x.factor == y.factor,
            _ => false,
        },
        _ => false,
    }
}

/// Two UCUM codes on the same scale (for example, mg/dL and cg/L): equal, or the same dimensions and
/// factor. Both sides are already UCUM; [`same_scale`] is the rule for printed or absent units.
pub(crate) fn same_ucum_scale(a: &str, b: &str) -> bool {
    a == b || matches!((parse_ucum(a), parse_ucum(b)), (Ok(x), Ok(y)) if x.dims == y.dims && x.factor == y.factor)
}

/// Where a unit string came from, which decides whether UCUM syntax or display synonyms win
/// (for example, `m/uL` is valid UCUM metre/microlitre as a FHIR code, but `10*6/uL` as a printed
/// report unit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitOrigin {
    /// Printed or typed display text from a report or form: display synonyms first (`to_ucum`),
    /// falling back to the trimmed text when unreadable.
    Display,
    /// Printed or typed display text from a report or form: display synonyms first (`to_ucum`),
    /// returning `None` when the result is not valid UCUM.
    DisplayUcum,
    /// A received FHIR UCUM code, reviewer-entered `unit_ucum`, or stored received basis unit:
    /// valid UCUM syntax first (`parse_ucum`), falling back to `to_ucum` only if it yields valid
    /// UCUM.
    UcumCode,
}

/// Turn a unit string into its canonical unit for `origin`, or `None` when blank/placeholder (or
/// unreadable as UCUM for [`UnitOrigin::UcumCode`] / [`UnitOrigin::DisplayUcum`]).
pub fn read_unit(raw: Option<&str>, origin: UnitOrigin) -> Option<String> {
    let s = raw?.trim();
    if is_absent_unit(Some(s)) {
        return None;
    }
    match origin {
        UnitOrigin::UcumCode => read_code(s).filter(|c| parse_ucum(c).is_ok()),
        UnitOrigin::DisplayUcum => to_ucum(Some(s)).filter(|c| parse_ucum(c).is_ok()),
        UnitOrigin::Display => Some(to_ucum(Some(s)).unwrap_or_else(|| s.to_string())),
    }
}

/// A unit string paired with its provenance: authoritative UCUM code vs printed/typed display text.
/// Passed end-to-end through derivation (`DeriveIn`) and range-basis construction (`read_basis`)
/// so an authoritative UCUM code (such as `m/uL`) is never re-parsed through display synonyms
/// (`10*6/uL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitInput<'a> {
    /// Authoritative UCUM code (received FHIR code, reviewer `unit_ucum`, stored `unit_ucum`).
    Ucum(&'a str),
    /// Printed or typed display text from a report or form.
    Display(&'a str),
}

impl<'a> UnitInput<'a> {
    /// Build a [`UnitInput`] from an optional explicit UCUM code and an optional display unit.
    /// When an explicit code is present (non-blank/non-placeholder), it is NEVER replaced by the
    /// display unit — even if unreadable (`103/uL`, `Mil/mcL`) — so `DeriveIn.unit_ucum` reads it
    /// strictly via [`read_code`]. Only when no explicit code is present is `display` used.
    pub fn from_pair(ucum: Option<&'a str>, display: Option<&'a str>) -> Option<Self> {
        if let Some(u) = ucum.map(str::trim).filter(|s| !is_absent_unit(Some(s))) {
            return Some(Self::Ucum(u));
        }
        display
            .map(str::trim)
            .filter(|s| !is_absent_unit(Some(s)))
            .map(Self::Display)
    }

    /// Classify an already-resolved unit string (such as a stored `RefBasis::unit` or `RangeInput`
    /// scale unit): valid UCUM stays [`UnitInput::Ucum`] (never rewritten by display synonyms),
    /// while an unreadable display unit stays [`UnitInput::Display`] (preserved rather than dropped).
    pub fn from_stored(unit: Option<&'a str>) -> Option<Self> {
        let s = unit.map(str::trim).filter(|s| !is_absent_unit(Some(s)))?;
        if parse_ucum(s).is_ok() {
            Some(Self::Ucum(s))
        } else {
            Some(Self::Display(s))
        }
    }

    /// The underlying raw text (for diagnostic messages).
    pub fn raw(self) -> &'a str {
        match self {
            Self::Ucum(s) | Self::Display(s) => s,
        }
    }

    /// Resolve to the canonical scale unit (UCUM code, or trimmed display text when unreadable).
    pub fn resolve(self) -> Option<String> {
        match self {
            Self::Ucum(s) => read_unit(Some(s), UnitOrigin::UcumCode),
            Self::Display(s) => read_unit(Some(s), UnitOrigin::Display),
        }
    }

    /// Resolve to a valid UCUM code only (`None` for unreadable display text). Never applies
    /// display synonyms to [`UnitInput::Ucum`].
    pub fn as_ucum(self) -> Option<String> {
        match self {
            Self::Ucum(s) => read_unit(Some(s), UnitOrigin::UcumCode),
            Self::Display(s) => read_unit(Some(s), UnitOrigin::DisplayUcum),
        }
    }
}

/// The unit of a value, or of one reference bound, as every scale decision reads it: the UCUM code
/// its source gave when we can read it ([`UnitOrigin::UcumCode`]), else its display unit read as
/// printed ([`UnitOrigin::Display`]), so two units we cannot read stay two units. None when neither
/// names a unit. Each endpoint of a range has a unit of its own.
///
/// This is the one place a unit is chosen for a scale decision: writers, the review judge, rederive,
/// the trend view and the rules engine pass their units through it and compare them with
/// [`same_scale`], and never read a display unit or a stored `unit_ucum` for a scale by themselves.
pub fn unit_of(ucum: Option<&str>, display: Option<&str>) -> Option<String> {
    read_unit(ucum, UnitOrigin::UcumCode).or_else(|| read_unit(display, UnitOrigin::Display))
}

/// The method a note in the unit column names: `mg/dL (calc)` and `(calc)` say the value was
/// calculated. The only note we read today is that one.
pub fn method_note(printed: &str) -> Option<&'static str> {
    METHOD_NOTE.is_match(&fold_unit(printed)).then_some("calculated")
}

/// A stored row's method as its source's, for a replay or a correction to pass back: None when the
/// note in the unit the row was read from (`mg/dL (calc)`) names that method. The note gave it, not
/// the source, so the note is read again, last, from the unit being derived, and a note taken out
/// takes its method with it. A `received` row (see [`crate::received`]) keeps its method: its code
/// came from the source and named the method there.
pub fn source_method<'a>(stored: Option<&'a str>, printed_unit: Option<&str>, received: bool) -> Option<&'a str> {
    stored.filter(|m| received || printed_unit.and_then(method_note) != Some(*m))
}

/// The text of a unit cell that could name a unit, folded, or None when nothing is printed there:
/// an empty cell, a placeholder dash, or a method note alone.
fn unit_text(printed: &str) -> Option<String> {
    // Some US labs print `mg/dL (calc)` on a calculated value. The note is not part of the unit, and
    // a note alone (`(calc)` on a ratio) is no unit at all. `method_note` reads what it says.
    // A per-creatinine suffix before the note (`mg/g creat (calc)`) is gone already: `fold_unit` drops
    // it while whitespace still shows where its word starts.
    let s = METHOD_NOTE.replace(&fold_unit(printed), "").into_owned();
    // any run of dashes is a placeholder: `-`, `--`, an em dash, a figure dash, a horizontal bar
    let dash = |c: char| c == '-' || ('\u{2010}'..='\u{2015}').contains(&c);
    (!s.is_empty() && s != "." && !s.chars().all(dash)).then_some(s)
}

/// True when a unit cell holds text we cannot read as a unit. `to_ucum` answers None for that and
/// for an empty cell alike; a test with no unit of its own must tell the two apart (issue 383).
pub fn is_unread(printed: &str) -> bool {
    unit_text(printed).is_some() && read_unit(Some(printed), UnitOrigin::DisplayUcum).is_none()
}

/// A unit cell as every reader of a measurement takes it: the UCUM code, and whether the cell holds
/// something we cannot read. A received code is the unit and display text beside it holds nothing; a
/// received code nothing can read is unread, as printed text is. A placeholder code (`-`, `--`, `.`)
/// is no code, as [`UnitInput::from_pair`] reads it on replay: the display text decides (issue 431).
pub fn read_unit_cell(code: Option<&str>, printed: Option<&str>) -> (Option<String>, bool) {
    match (
        code.filter(|c| !is_absent_unit(Some(c))),
        printed.filter(|p| !p.is_empty()),
    ) {
        (Some(code), _) => {
            let ucum = read_code(code);
            let unread = ucum.is_none();
            (ucum, unread)
        }
        (None, Some(printed)) => (read_unit(Some(printed), UnitOrigin::DisplayUcum), is_unread(printed)),
        (None, None) => (None, false),
    }
}

/// The UCUM code for a unit as printed, or None when we cannot read it.
pub fn to_ucum(printed: Option<&str>) -> Option<String> {
    let s = unit_text(printed?)?;
    if let Some(c) = cased(&s) {
        return Some(c.into());
    }
    let mut low = s.to_lowercase();
    // US labs write micro as `mc`: `Thous/mcL` is `Thous/uL`. Read it once, so every whole spelling
    // below matches either way (`M/mcL` is millions per microlitre, not metres). A US `Mil/mcL` means
    // millions, but the Spanish `mil/uL` means thousands, so `Mil/mcL` stays unread.
    if let Some(head) = low.strip_suffix("/mcl").filter(|head| *head != "mil") {
        low = format!("{head}/ul");
    }
    if let Some(c) = synonym(&low) {
        return Some(c.into());
    }
    if LOST_EXPONENT.is_match(&low) {
        return None;
    }
    if let Some(m) = TEN_POWER.captures(&low) {
        let n: u32 = m.get(1).or(m.get(2))?.as_str().parse().ok()?;
        return from_printed(&m[3])
            .filter(|rest| !rest.is_empty())
            .map(|rest| format!("10*{n}/{rest}"))
            .filter(|code| parse_ucum(code).is_ok());
    }
    if parse(&s, false).is_ok() {
        return Some(s); // already valid UCUM, case and all: keep it
    }
    from_printed(&low)
}

/// The UCUM code a received unit code stands for, or None when we cannot read it. A code our
/// parser accepts keeps its own meaning: `uS` is microsiemens and `m/uL` metres per microlitre, even
/// though a report printing them means microseconds or millions. The only rewrite is the litre
/// spelled `l`, which UCUM defines beside `L` (`mg/dl` is `mg/dL`). Only a code the parser rejects
/// is read as a printed unit (`bil/L` is `10*9/L`, `K/uL` is `10*3/uL`). A count whose exponent may
/// have lost its superscript (`103/uL`) stays unread, as it does when printed.
pub fn read_code(code: &str) -> Option<String> {
    if LOST_EXPONENT.is_match(&code.to_lowercase()) {
        return None;
    }
    if parse_ucum(code).is_ok() {
        return Some(upper_litre(code));
    }
    to_ucum(Some(code))
}

/// A unit code received in a UCUM field as we store it: `read_code`'s reading, or the code as
/// received when we cannot read it (`Cel`, `[lb_av]`). The FHIR import and re-derivation both call
/// this, so they always agree.
pub fn received_code(code: &str) -> String {
    read_code(code).unwrap_or_else(|| code.to_string())
}

/// A parsed code with every litre atom spelled `L`: `mg/dl` is `mg/dL`, `l` is `L`.
fn upper_litre(code: &str) -> String {
    TOKEN
        .find_iter(code)
        .map(|m| {
            let tok = m.as_str();
            let mut chars = tok.chars();
            let litre = tok == "l"
                || (chars.next().and_then(prefix).is_some() && chars.as_str() == "l" && atom_def(tok).is_none());
            if litre {
                format!("{}L", &tok[..tok.len() - 1])
            } else {
                tok.to_string()
            }
        })
        .collect()
}

/// `re.split(r"([/.])", s)`: the pieces with the separators kept.
fn split_keep(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, c) in s.char_indices() {
        if c == '/' || c == '.' {
            out.push(&s[start..i]);
            out.push(&s[i..i + 1]);
            start = i + 1;
        }
    }
    out.push(&s[start..]);
    out
}

fn from_printed(low: &str) -> Option<String> {
    let mut low = low.to_string();
    let mut area = "";
    if PER_AREA.is_match(&low) {
        low = PER_AREA.replace_all(&low, "").into_owned();
        area = "/{1.73_m2}";
    }
    let mut out = String::new();
    for (i, part) in split_keep(&low).into_iter().enumerate() {
        if part == "/" || part == "." {
            out.push_str(part);
            continue;
        }
        if part.is_empty() {
            if i == 0 {
                continue; // leading "/"
            }
            return None;
        }
        out.push_str(&atom_printed(part)?);
    }
    out.push_str(area);
    parse_ucum(&out).ok().map(|_| out)
}

fn atom_printed(part: &str) -> Option<String> {
    let m = ATOM_PRINTED.captures(part)?;
    let count = m.get(1).map(|x| x.as_str());
    let word = m.get(2).map_or("", |x| x.as_str());
    let exp = m.get(3).map_or("", |x| x.as_str());
    let (pre, atom) = match atom_lc(word) {
        Some(a) => ("", a),
        None => {
            if let Some(rest) = word.strip_prefix("mc")
                && let Some(a) = prefixable_lc(rest)
            {
                ("u", a)
            } else {
                let mut chars = word.chars();
                let first = chars.next()?;
                match (prefix(first), prefixable_lc(chars.as_str())) {
                    (Some(_), Some(a)) => (&word[..first.len_utf8()], a),
                    _ => return None,
                }
            }
        }
    };
    let text = format!("{pre}{atom}{exp}");
    Some(match count {
        Some(c) => format!("({c}.{text})"),
        None => text,
    })
}

// ------------------------------------------------------------------ conversion ----

pub const HBA1C_GROUP: &str = "hba1c";

/// NGSP/IFCC master equation: IFCC (mmol/mol) = 10.929 x (NGSP % - 2.15). https://ngsp.org/ifccngsp.asp
fn ngsp() -> (BigRational, BigRational) {
    (ratio(10929, 1000), ratio(215, 100))
}

/// Exact conversion; None when the units do not convert for this analyte.
pub fn convert_fraction(
    value: &BigRational,
    src: &str,
    dst: &str,
    alias_group: &str,
    molar_mass: Option<&BigRational>,
    valence: Option<i64>,
) -> Option<BigRational> {
    if alias_group == HBA1C_GROUP && ((src == "%" && dst == "mmol/mol") || (src == "mmol/mol" && dst == "%")) {
        let (slope, offset) = ngsp();
        return Some(if src == "%" {
            slope * (value - offset)
        } else {
            value / slope + offset
        });
    }
    let a = parse_ucum(src).ok()?;
    let b = parse_ucum(dst).ok()?;
    let mut base = value * &a.factor;
    let diff: Vec<i32> = a.dims.iter().zip(b.dims).map(|(x, y)| x - y).collect();
    let (mass, eq, mol) = (diff[G], diff[EQ], diff[MOL]);
    if diff
        .iter()
        .enumerate()
        .any(|(i, d)| *d != 0 && i != G && i != MOL && i != EQ)
        || mass + eq + mol != 0
    {
        return None;
    }
    if mass != 0 {
        let mm = molar_mass?;
        if mm.is_zero() {
            return None;
        }
        base /= pow(mm, i64::from(mass));
    }
    if eq != 0 {
        let v = valence.filter(|v| *v != 0)?;
        base /= pow(&int(v), i64::from(eq));
    }
    if b.factor.is_zero() {
        return None;
    }
    Some(base / b.factor)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Core cannot call [`fold_unit`]: its own test for a cell that prints no unit answers as the fold
    /// does, for every character alone and beside a hyphen.
    #[test]
    fn an_absent_unit_is_the_one_the_fold_leaves_empty() {
        let folded = |cell: &str| matches!(fold_unit(cell).as_str(), "" | "-" | "--" | ".");
        let cells = [
            "", " ", "-", "--", ".", "−", "–", "－", "⁻", " - ", "kg", "mg/dL", "10³/µL", "{INR}", "---",
        ];
        for cell in cells {
            assert_eq!(is_absent_unit(Some(cell)), folded(cell), "{cell:?}");
        }
        for c in '\0'..='\u{ffff}' {
            for cell in [c.to_string(), format!("-{c}")] {
                assert_eq!(is_absent_unit(Some(&cell)), folded(&cell), "{cell:?}");
            }
        }
    }

    #[test]
    fn split_keeps_separators() {
        assert_eq!(split_keep("/ul"), vec!["", "/", "ul"]);
        assert_eq!(split_keep("mg/dl"), vec!["mg", "/", "dl"]);
        assert_eq!(split_keep("ml/min/"), vec!["ml", "/", "min", "/", ""]);
    }

    #[test]
    fn a_trailing_slash_parses_as_python_does() {
        assert_eq!(parse_ucum("mg/").map(|u| u.dims), Ok(D_MASS));
        assert!(parse_ucum("mg.(").is_err());
    }

    #[test]
    fn huge_exponents_and_deep_nesting_are_refused() {
        assert!(parse_ucum("10*25/L").is_ok());
        assert!(parse_ucum("10*100/L").is_ok());
        assert!(parse_ucum("10*999999999/L").is_err());
        assert!(parse_ucum("10*-999999999/L").is_err());
        assert!(parse_ucum("mg999999999").is_err());
        assert!(parse_ucum("m-101").is_err());
        assert!(parse_ucum("m-9223372036854775808").is_err()); // i64::MIN has no abs()
        assert!(parse_ucum("m3").is_ok());
        let ok = format!("{}mg{}", "(".repeat(MAX_DEPTH), ")".repeat(MAX_DEPTH));
        assert_eq!(parse_ucum(&ok).map(|u| u.dims), Ok(D_MASS));
        let deep = format!("{}mg{}", "(".repeat(100_000), ")".repeat(100_000));
        assert!(parse_ucum(&deep).is_err());
    }

    #[test]
    fn a_range_judges_only_a_value_on_its_own_scale() {
        assert!(same_scale(None, Some("-")));
        assert!(same_scale(Some("/uL"), Some("/µL")));
        assert!(same_scale(Some("/uL"), Some("/mm3")));
        assert!(same_scale(Some("mg/dL"), Some("mg/dl")));
        assert!(!same_scale(Some("/uL"), None));
        assert!(!same_scale(None, Some("/uL")));
        assert!(!same_scale(Some("/uL"), Some("10^3/uL")));
        assert!(!same_scale(Some("mg/dL"), Some("mmol/L")));
        assert!(!same_scale(Some("mg/dL"), Some("g/L")));
    }

    #[test]
    fn a_unit_is_its_ucum_code_first_then_its_display() {
        // a code we read wins over any display, readable or not
        assert_eq!(
            unit_of(Some("mg/dL"), Some("milligrams per deciliter")).as_deref(),
            Some("mg/dL")
        );
        assert_eq!(unit_of(Some("g/L"), Some("mg/dL")).as_deref(), Some("g/L"));
        // no code, or one we cannot read: the display read as UCUM, else as printed
        assert_eq!(unit_of(None, Some("mg/dl")), unit_of(Some("mg/dL"), None));
        assert_eq!(unit_of(Some("not a unit"), Some("mmol/L")).as_deref(), Some("mmol/L"));
        assert_eq!(
            unit_of(None, Some(" milligrams per deciliter ")).as_deref(),
            Some("milligrams per deciliter")
        );
        // a blank or a placeholder names no unit
        assert_eq!(unit_of(Some(" "), Some("-")), None);
        assert_eq!(unit_of(None, None), None);
        // the scale rule reads the identities
        assert!(same_scale(
            unit_of(Some("mg/dL"), Some("milligrams per deciliter")).as_deref(),
            unit_of(None, Some("mg/dL")).as_deref()
        ));
        assert!(!same_scale(
            unit_of(Some("mmol/L"), Some("mg/dL")).as_deref(),
            unit_of(None, Some("mg/dL")).as_deref()
        ));
    }

    #[test]
    fn a_stored_unit_identity_reads_back_as_itself() {
        // a basis stores the identity; reading it again as a display gives the same identity
        for unit in [
            "10*3/uL",
            "/uL",
            "mg/dL",
            "mmol/L",
            "ng/mL",
            "%",
            "{INR}",
            "milligrams per deciliter",
        ] {
            let once = unit_of(None, Some(unit));
            assert_eq!(unit_of(None, once.as_deref()), once, "{unit}");
            assert_eq!(
                unit_of(once.as_deref(), None),
                once.filter(|u| parse_ucum(u).is_ok()),
                "{unit}"
            );
        }
    }

    #[test]
    fn unit_of_and_same_scale_preserve_valid_ucum_m_per_ul() {
        assert_eq!(unit_of(Some("m/uL"), None).as_deref(), Some("m/uL"));
        assert!(!same_scale(Some("10*6/uL"), Some("m/uL")));
        assert_eq!(unit_of(None, Some("m/ul")).as_deref(), Some("10*6/uL"));
    }
}
