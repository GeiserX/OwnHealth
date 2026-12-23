//! Bgzipped, tabix-indexed VCFs with noodles: what `pysam.VariantFile(..., index_filename=...)` did.
//!
//! The index is read from its own path or reader (blob names are hashes); the data from any reader
//! that seeks, so an encrypted blob is read in place, record by record. `fetch` answers the records that
//! overlap a 1-based closed range the way htslib's tabix iterator does: a record spans POS to its
//! INFO/END, else to POS + len(REF) - 1. Only the first sample is read; the fields the lookups need
//! are parsed from the text line.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufRead, Read, Seek, Write};
use std::path::Path;

use noodles::bgzf;
use noodles::core::Position;
use noodles::core::region::Interval;
use noodles::csi::BinningIndex;
use noodles::csi::binning_index::index::header::Builder as HeaderBuilder;
use noodles::csi::binning_index::index::reference_sequence::bin::Chunk;
use noodles::tabix;

use crate::sensitive::norm_chrom;

/// One VCF data line, as pysam showed it.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub chrom: String,
    /// 1-based POS.
    pub pos: i64,
    /// 1-based closed end: INFO/END, else POS + len(REF) - 1 (pysam's `stop`).
    pub end: i64,
    /// The last base the record may touch, for gating lookups, never short of its REF bases: INFO/END when
    /// given; else, for a symbolic allele such as `<DEL>`, POS + |SVLEN|, or `UNKNOWN_REACH` when neither
    /// is given (the file does not say how far it goes); else `end`.
    pub reach: i64,
    /// None for `.`.
    pub id: Option<String>,
    pub reference: String,
    /// Empty for `.` (pysam's `alts` is None then).
    pub alts: Vec<String>,
    pub format: Vec<String>,
    /// The first sample's values, None when the file has no sample column.
    pub sample: Option<Vec<String>>,
    /// True for a legacy line past `MAX_LINE` that reached the query: callers fail closed to
    /// `not_covered` without returning an error.
    pub unreadable: bool,
    /// A breakend (an ALT that names a mate with `[` or `]`): its mate may sit anywhere in the genome.
    /// Known for an unreadable line too, whose `alts` are not kept.
    pub breakend: bool,
}

/// The reach of a symbolic allele with neither END nor SVLEN: past every contig, so a gate withholds it
/// whenever a withheld gene lies anywhere after it.
pub const UNKNOWN_REACH: i64 = i64::MAX;
/// The last position of the longest GRCh38 chromosome (chr1).
pub const GRCH38_MAX_POS: i64 = 248_956_422;
/// The longest CHROM value accepted at import.
pub const MAX_CHROM_LEN: usize = 64;
/// The most digits in a plain GRCh38 coordinate (`GRCH38_MAX_POS` has 9).
pub const MAX_POS_DIGITS: usize = 9;
/// The most ALT alleles or comma-separated SVLEN values accepted on one record at import.
pub const MAX_ALTS: usize = 64;
/// The longest symbolic ALT token (`<DEL>`, `<DUP:TANDEM>`, `<CN0>`, ...) accepted at import.
pub const MAX_SYMBOLIC_LEN: usize = 64;

fn is_control(b: u8) -> bool {
    b < 0x20 || b == 0x7f
}

fn is_plain_chrom(b: &[u8]) -> bool {
    !b.is_empty() && b.len() <= MAX_CHROM_LEN && b.iter().all(|&c| (0x21..=0x7e).contains(&c))
}

fn parse_plain_pos(b: &[u8]) -> Option<i64> {
    if b.is_empty() || b.len() > MAX_POS_DIGITS || b[0] == b'0' || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let v: i64 = std::str::from_utf8(b).ok()?.parse().ok()?;
    (1..=GRCH38_MAX_POS).contains(&v).then_some(v)
}

fn is_plain_bases(b: &[u8]) -> bool {
    !b.is_empty()
        && b.iter()
            .all(|&c| matches!(c, b'A' | b'C' | b'G' | b'T' | b'N' | b'a' | b'c' | b'g' | b't' | b'n'))
}

fn is_known_symbolic_alt(a: &[u8]) -> bool {
    if a == b"<NON_REF>" || a == b"<*>" {
        return true;
    }
    if a.len() < 3 || a.len() > MAX_SYMBOLIC_LEN || a.first() != Some(&b'<') || a.last() != Some(&b'>') {
        return false;
    }
    let inner = &a[1..a.len() - 1];
    let mut parts = inner.split(|&b| b == b':');
    let Some(base) = parts.next() else {
        return false;
    };
    let known_base = matches!(base, b"DEL" | b"INS" | b"DUP" | b"INV" | b"CNV" | b"BND")
        || (base.starts_with(b"CN") && base.len() >= 3 && base.len() <= 6 && base[2..].iter().all(u8::is_ascii_digit));
    known_base
        && parts.all(|sub| !sub.is_empty() && sub.iter().all(|&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'))
}

fn is_plain_mate(mate: &[u8]) -> bool {
    let Some(colon) = mate.iter().rposition(|&b| b == b':') else {
        return false;
    };
    let (chrom, pos) = (&mate[..colon], &mate[colon + 1..]);
    is_plain_chrom(chrom) && !chrom.contains(&b'[') && !chrom.contains(&b']') && parse_plain_pos(pos).is_some()
}

fn is_plain_breakend_alt(a: &[u8]) -> bool {
    let Some(first) = a.first().copied() else {
        return false;
    };
    let (seq, mate) = if first == b'[' || first == b']' {
        let rest = &a[1..];
        let Some(close) = rest.iter().position(|&b| b == first) else {
            return false;
        };
        (&rest[close + 1..], &rest[..close])
    } else {
        let Some(last) = a.last().copied().filter(|&b| b == b'[' || b == b']') else {
            return false;
        };
        let before = &a[..a.len() - 1];
        let Some(open) = before.iter().position(|&b| b == last) else {
            return false;
        };
        (&before[..open], &before[open + 1..])
    };
    is_plain_bases(seq) && is_plain_mate(mate)
}

fn is_plain_alt_allele(a: &[u8]) -> bool {
    a == b"*" || is_plain_bases(a) || is_known_symbolic_alt(a) || is_plain_breakend_alt(a)
}

fn is_plain_alt(b: &[u8]) -> bool {
    if b == b"." {
        return true;
    }
    if b.is_empty() {
        return false;
    }
    let mut count = 0usize;
    for allele in b.split(|&c| c == b',') {
        count += 1;
        if count > MAX_ALTS || !is_plain_alt_allele(allele) {
            return false;
        }
    }
    true
}

fn is_plain_svlen_item(item: &[u8]) -> bool {
    if item == b"." || item == b"0" {
        return true;
    }
    let digits = item.strip_prefix(b"-").unwrap_or(item);
    parse_plain_pos(digits).is_some()
}

fn is_plain_svlen(v: &[u8]) -> bool {
    if v.is_empty() {
        return false;
    }
    let mut count = 0usize;
    for item in v.split(|&b| b == b',') {
        count += 1;
        if count > MAX_ALTS || !is_plain_svlen_item(item) {
            return false;
        }
    }
    true
}

/// Checks one VCF data line against the canonical-input rule (#506). Returns the failing field name
/// on error, never any bytes from the line.
pub fn check_plain_record(raw: &[u8]) -> std::result::Result<(), &'static str> {
    let line = raw.strip_suffix(b"\n").unwrap_or(raw);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let mut cols = line.split(|&b| b == b'\t');
    let chrom = cols.next().ok_or("record")?;
    let pos = cols.next().ok_or("record")?;
    let _id = cols.next().ok_or("record")?;
    let reference = cols.next().ok_or("record")?;
    let alt = cols.next().ok_or("record")?;
    let _qual = cols.next().ok_or("record")?;
    let _filter = cols.next().ok_or("record")?;
    let info = cols.next().ok_or("record")?;
    if !is_plain_chrom(chrom) {
        return Err("CHROM");
    }
    if parse_plain_pos(pos).is_none() {
        return Err("POS");
    }
    if !is_plain_bases(reference) {
        return Err("REF");
    }
    if !is_plain_alt(alt) {
        return Err("ALT");
    }
    for entry in info.split(|&b| b == b';') {
        if let Some(v) = entry.strip_prefix(b"END=")
            && parse_plain_pos(v).is_none()
        {
            return Err("END");
        }
        if let Some(v) = entry.strip_prefix(b"SVLEN=")
            && !is_plain_svlen(v)
        {
            return Err("SVLEN");
        }
        if entry.iter().any(|&b| is_control(b)) {
            return Err("INFO");
        }
    }
    Ok(())
}

/// An ALT that names a breakend mate (`G]17:198982]`, `[13:123457[A`).
pub fn is_breakend_alt(alt: &str) -> bool {
    alt.contains('[') || alt.contains(']')
}

/// pysam's `stop` and the reach (see [`Record::reach`]) of a record at `pos` with `ref_len` REF bases,
/// these ALT alleles and this INFO text.
pub fn end_and_reach(pos: i64, ref_len: usize, alts: &[&str], info: &str) -> (i64, i64) {
    let field = |key: &str| info.split(';').find_map(|kv| kv.strip_prefix(key));
    let info_end = field("END=").and_then(|v| v.parse::<i64>().ok());
    let ref_end = pos.saturating_add(ref_len.max(1) as i64 - 1);
    let end = info_end.unwrap_or(ref_end);
    // SVLEN has one value per allele (Number=A) and is negative for a deletion. A symbolic allele whose
    // length is missing (`.`), unparsable or unrepresentable has an unknown reach; a file that writes one
    // SVLEN for several alleles applies it to each. The longest reach counts.
    let lens: Vec<&str> = field("SVLEN=").map_or_else(Vec::new, |v| v.split(',').collect());
    let reach_of = |i: usize| -> i64 {
        let raw = match lens.len() {
            n if n == alts.len() => lens.get(i),
            1 => lens.first(),
            _ => None,
        };
        raw.and_then(|n| n.parse::<i64>().ok())
            .and_then(i64::checked_abs)
            .map_or(UNKNOWN_REACH, |len| pos.saturating_add(len))
    };
    let reach = match info_end {
        Some(e) => e.max(ref_end),
        None => alts
            .iter()
            .enumerate()
            .filter(|(_, a)| a.starts_with('<') && **a != "<NON_REF>" && **a != "<*>")
            .map(|(i, _)| reach_of(i))
            .max()
            .map_or(end, |r| r.max(end)),
    };
    (end, reach)
}

/// POS as written: an optional sign, any number of leading zeros, then an i64 (what `str::parse` takes).
/// The extent scan and the lookups read POS with this one rule, so a record one of them reads never
/// vanishes from the other.
pub fn parse_pos(text: &[u8]) -> Option<i64> {
    let (negative, digits) = match text {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        _ => (false, text),
    };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let first = digits.iter().position(|&b| b != b'0').unwrap_or(digits.len());
    let significant = &digits[first..];
    if significant.len() > 20 {
        return None;
    }
    let n: i128 = if significant.is_empty() {
        0
    } else {
        std::str::from_utf8(significant).ok()?.parse().ok()?
    };
    i64::try_from(if negative { -n } else { n }).ok()
}

/// The longest CHROM kept by [`LineHead`]: a longer name matches no contig.
const HEAD_NAME: usize = 256;
/// The most POS bytes kept after the leading zeros: a longer number is no i64.
const HEAD_POS: usize = 32;
/// The longest END or SVLEN value kept; a longer one cannot be read, and the record's reach is unknown.
const HEAD_FIELD: usize = 1 << 20;
/// The most ALT alleles kept; with more, the record's reach is unknown.
const HEAD_ALTS: usize = 1 << 20;

/// What decides where an ALT allele lets a record reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AltKind {
    /// A sequence, a breakend or any other text.
    Plain,
    /// `<DEL>` and other symbolic alleles.
    Symbolic,
    /// `<NON_REF>` or `<*>`.
    Block,
    /// `.`: no ALT when it stands alone.
    Dot,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum InfoState {
    /// Reading an entry's key.
    #[default]
    Key,
    End,
    Svlen,
    /// An entry the reach does not depend on.
    Skip,
}

/// The fields of one VCF data line that say where its record is and how far it reaches: CHROM, POS,
/// the length of REF, the kind of each ALT, and the first INFO END and SVLEN values. A line of any
/// length is read; every other field, an ID or an annotation however long and whatever its encoding,
/// streams past unkept and changes nothing. With `keep_raw` the line itself is kept too, up to
/// `MAX_LINE`, for a caller that parses a line it needs.
#[derive(Debug, Default)]
pub(crate) struct LineHead {
    /// Columns on the line.
    pub(crate) cols: usize,
    pub(crate) chrom: Vec<u8>,
    /// CHROM longer than `HEAD_NAME`.
    pub(crate) chrom_over: bool,
    /// POS without its leading zeros.
    pos: Vec<u8>,
    pos_bytes: usize,
    pos_zero: bool,
    pos_bad: bool,
    pub(crate) ref_len: usize,
    alts: Vec<AltKind>,
    /// An ALT holds a `[` or `]`, as [`is_breakend_alt`] says.
    pub(crate) breakend: bool,
    tok: [u8; 9],
    tok_len: usize,
    key: Vec<u8>,
    info: InfoState,
    end: Option<Vec<u8>>,
    svlen: Option<Vec<u8>>,
    /// More ALT alleles than `HEAD_ALTS`.
    alts_over: bool,
    /// An END or SVLEN value longer than `HEAD_FIELD`.
    field_over: bool,
    cr: usize,
    keep_raw: bool,
    pub(crate) raw: Vec<u8>,
    /// The line is longer than `MAX_LINE`; `raw` holds its start only.
    pub(crate) raw_over: bool,
}

impl LineHead {
    pub(crate) fn new(keep_raw: bool) -> LineHead {
        LineHead {
            keep_raw,
            ..LineHead::default()
        }
    }

    /// Empty again, keeping the buffers.
    fn reset(&mut self) {
        let mut fresh = LineHead::new(self.keep_raw);
        for (mine, theirs) in [
            (&mut self.chrom, &mut fresh.chrom),
            (&mut self.pos, &mut fresh.pos),
            (&mut self.key, &mut fresh.key),
            (&mut self.raw, &mut fresh.raw),
        ] {
            mine.clear();
            std::mem::swap(mine, theirs);
        }
        self.alts.clear();
        std::mem::swap(&mut self.alts, &mut fresh.alts);
        *self = fresh;
    }

    /// Reads one line; false at the end of the input.
    pub(crate) fn read(&mut self, r: &mut dyn BufRead) -> io::Result<bool> {
        self.reset();
        let mut any = false;
        loop {
            let buf = r.fill_buf()?;
            if buf.is_empty() {
                if any {
                    self.finish();
                }
                return Ok(any);
            }
            any = true;
            let newline = buf.iter().position(|&b| b == b'\n');
            let take = newline.map_or(buf.len(), |i| i + 1);
            for &b in &buf[..newline.unwrap_or(buf.len())] {
                self.feed(b);
            }
            if self.keep_raw {
                let room = (MAX_LINE as usize + 1).saturating_sub(self.raw.len());
                self.raw.extend_from_slice(&buf[..take.min(room)]);
                self.raw_over |= self.raw.len() as u64 > MAX_LINE;
            }
            r.consume(take);
            if newline.is_some() {
                self.finish();
                return Ok(true);
            }
        }
    }

    /// One byte of the line. Carriage returns wait: at the end of the line they are dropped, as
    /// [`Record::parse`] trims them.
    fn feed(&mut self, b: u8) {
        if b == b'\r' {
            self.cr += 1;
            return;
        }
        for _ in 0..std::mem::take(&mut self.cr) {
            self.step(b'\r');
        }
        self.step(b);
    }

    fn finish(&mut self) {
        self.cr = 0;
        self.end_column();
    }

    fn end_column(&mut self) {
        match self.cols {
            4 => self.end_alt(),
            7 => self.end_entry(),
            _ => {}
        }
        self.cols += 1;
    }

    fn step(&mut self, b: u8) {
        if b == b'\t' {
            self.end_column();
            return;
        }
        match self.cols {
            0 => {
                if self.chrom.len() < HEAD_NAME {
                    self.chrom.push(b);
                } else {
                    self.chrom_over = true;
                }
            }
            1 => {
                let first = self.pos_bytes == 0;
                self.pos_bytes += 1;
                let leading = self.pos.iter().all(|&c| c == b'+' || c == b'-');
                if (b == b'+' || b == b'-') && !first {
                    self.pos_bad = true;
                } else if b == b'0' && leading {
                    self.pos_zero = true;
                } else if self.pos.len() < HEAD_POS {
                    self.pos.push(b);
                } else {
                    self.pos_bad = true;
                }
            }
            3 => self.ref_len = self.ref_len.saturating_add(1),
            4 => {
                if b == b',' {
                    self.end_alt();
                } else {
                    self.breakend |= b == b'[' || b == b']';
                    if let Some(slot) = self.tok.get_mut(self.tok_len) {
                        *slot = b;
                    }
                    self.tok_len = self.tok_len.saturating_add(1);
                }
            }
            7 => self.info_byte(b),
            _ => {}
        }
    }

    fn end_alt(&mut self) {
        let t = &self.tok[..self.tok_len.min(self.tok.len())];
        let kind = if self.tok_len == 1 && t == b"." {
            AltKind::Dot
        } else if (self.tok_len == 9 && t == b"<NON_REF>") || (self.tok_len == 3 && t == b"<*>") {
            AltKind::Block
        } else if t.first() == Some(&b'<') {
            AltKind::Symbolic
        } else {
            AltKind::Plain
        };
        if self.alts.len() < HEAD_ALTS {
            self.alts.push(kind);
        } else {
            self.alts_over = true;
        }
        self.tok_len = 0;
    }

    fn info_byte(&mut self, b: u8) {
        if b == b';' {
            self.end_entry();
            return;
        }
        let value = match self.info {
            InfoState::Skip => return,
            InfoState::Key => {
                self.key.push(b);
                let k = self.key.as_slice();
                self.info = if k == b"END=" {
                    if self.end.is_none() {
                        self.end = Some(Vec::new());
                        InfoState::End
                    } else {
                        InfoState::Skip
                    }
                } else if k == b"SVLEN=" {
                    if self.svlen.is_none() {
                        self.svlen = Some(Vec::new());
                        InfoState::Svlen
                    } else {
                        InfoState::Skip
                    }
                } else if b"END=".starts_with(k) || b"SVLEN=".starts_with(k) {
                    InfoState::Key
                } else {
                    InfoState::Skip
                };
                return;
            }
            InfoState::End => self.end.as_mut(),
            InfoState::Svlen => self.svlen.as_mut(),
        };
        if let Some(v) = value {
            if v.len() < HEAD_FIELD {
                v.push(b);
            } else {
                self.field_over = true;
                self.info = InfoState::Skip;
            }
        }
    }

    fn end_entry(&mut self) {
        self.key.clear();
        self.info = InfoState::Key;
    }

    /// A header line (`#`).
    pub(crate) fn is_header(&self) -> bool {
        self.chrom.first() == Some(&b'#')
    }

    /// POS, read by [`parse_pos`].
    pub(crate) fn pos(&self) -> Option<i64> {
        if self.pos_bad {
            return None;
        }
        if self.pos_zero && self.pos.iter().all(|&c| c == b'+' || c == b'-') {
            let mut p = self.pos.clone();
            p.push(b'0');
            return parse_pos(&p);
        }
        parse_pos(&self.pos)
    }

    /// The fields the reach depends on could not all be read.
    pub(crate) fn unreadable(&self) -> bool {
        self.alts_over || self.field_over
    }

    /// A gVCF reference block or a line with no ALT, as [`Record::is_block`] says.
    pub(crate) fn is_block(&self) -> bool {
        !self.alts_over
            && (self.alts == [AltKind::Dot]
                || (!self.alts.is_empty() && self.alts.iter().all(|k| *k == AltKind::Block)))
    }

    /// Only a symbolic ALT, END or SVLEN can take a record past its REF bases.
    pub(crate) fn may_reach_past_ref(&self) -> bool {
        self.unreadable() || self.end.is_some() || self.svlen.is_some() || self.alts.contains(&AltKind::Symbolic)
    }

    /// pysam's `stop` and the reach of the record at `pos`, the same as [`Record::parse`] gives for this
    /// line; the reach is unknown when its fields could not be read.
    pub(crate) fn end_and_reach(&self, pos: i64) -> (i64, i64) {
        if self.unreadable() {
            return (pos, UNKNOWN_REACH);
        }
        let alts: Vec<&str> = if self.alts == [AltKind::Dot] {
            Vec::new()
        } else {
            self.alts
                .iter()
                .map(|k| match k {
                    AltKind::Symbolic => "<S>",
                    AltKind::Block => "<*>",
                    AltKind::Plain | AltKind::Dot => "N",
                })
                .collect()
        };
        let mut info = String::new();
        if let Some(v) = &self.end {
            info.push_str("END=");
            info.push_str(&String::from_utf8_lossy(v));
        }
        if let Some(v) = &self.svlen {
            if !info.is_empty() {
                info.push(';');
            }
            info.push_str("SVLEN=");
            info.push_str(&String::from_utf8_lossy(v));
        }
        end_and_reach(pos, self.ref_len, &alts, &info)
    }
}

impl Record {
    pub fn parse(line: &str) -> Option<Record> {
        let cols: Vec<&str> = line.trim_end_matches(['\n', '\r']).split('\t').collect();
        if cols.len() < 8 {
            return None;
        }
        let pos = parse_pos(cols[1].as_bytes())?;
        let reference = cols[3].to_string();
        let alts: Vec<String> = if cols[4] == "." {
            Vec::new()
        } else {
            cols[4].split(',').map(str::to_string).collect()
        };
        let alt_refs: Vec<&str> = alts.iter().map(String::as_str).collect();
        let (end, reach) = end_and_reach(pos, reference.len(), &alt_refs, cols[7]);
        let format = cols
            .get(8)
            .map_or_else(Vec::new, |f| f.split(':').map(str::to_string).collect());
        let sample = cols.get(9).map(|s| s.split(':').map(str::to_string).collect());
        let breakend = alts.iter().any(|a| is_breakend_alt(a));
        Some(Record {
            chrom: cols[0].to_string(),
            pos,
            end,
            reach,
            id: (cols[2] != ".").then(|| cols[2].to_string()),
            reference,
            alts,
            format,
            sample,
            unreadable: false,
            breakend,
        })
    }

    /// A placeholder for a legacy line past `MAX_LINE` that reached the query: callers fail closed
    /// to `not_covered` without returning an error.
    pub fn unreadable(chrom: String, pos: i64, end: i64, reach: i64, breakend: bool) -> Record {
        Record {
            chrom,
            pos,
            end,
            reach,
            id: None,
            reference: String::new(),
            alts: Vec::new(),
            format: Vec::new(),
            sample: None,
            unreadable: true,
            breakend,
        }
    }

    /// A gVCF reference block: no ALT, or only `<NON_REF>` / `<*>`.
    pub fn is_block(&self) -> bool {
        self.alts.is_empty() || self.alts.iter().all(|a| a == "<NON_REF>" || a == "<*>")
    }

    /// REF then ALT (pysam's `alleles`).
    pub fn alleles(&self) -> Vec<&str> {
        std::iter::once(self.reference.as_str())
            .chain(self.alts.iter().map(String::as_str))
            .collect()
    }

    /// One FORMAT value of the first sample: None when the key is absent or the value is `.`.
    pub fn sample_value(&self, key: &str) -> Option<&str> {
        let i = self.format.iter().position(|k| k == key)?;
        let v = self.sample.as_ref()?.get(i)?.as_str();
        (!v.is_empty() && v != ".").then_some(v)
    }

    /// The GT alleles (None for `.`) and whether every separator is `|`.
    pub fn genotype(&self) -> (Vec<Option<usize>>, bool) {
        let Some(gt) = self.sample_value("GT") else {
            return (vec![None], false);
        };
        let alleles: Vec<Option<usize>> = gt.split(['/', '|']).map(|a| a.parse().ok()).collect();
        let seps: Vec<char> = gt.chars().filter(|c| *c == '/' || *c == '|').collect();
        let phased = !seps.is_empty() && seps.iter().all(|c| *c == '|');
        (alleles, phased)
    }
}

/// The largest .tbi we read, compressed or not. A whole-genome gVCF index is tens of MiB.
pub const MAX_INDEX_BYTES: u64 = 256 << 20;

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("not a tabix index: {message}"))
}

/// Reads a .tbi after checking its layout in memory, so no count in an uploaded index can make
/// noodles allocate more than the file holds (a huge n_bin aborted the process on allocation).
/// htslib refuses such files too ("could not open index").
pub fn read_tabix(path: &Path) -> io::Result<tabix::Index> {
    read_tabix_from(File::open(path)?)
}

/// `read_tabix` of an index read from `index`.
pub fn read_tabix_from(index: impl Read) -> io::Result<tabix::Index> {
    let mut compressed = Vec::new();
    index.take(MAX_INDEX_BYTES + 1).read_to_end(&mut compressed)?;
    let mut raw = Vec::new();
    bgzf::io::Reader::new(&compressed[..])
        .take(MAX_INDEX_BYTES + 1)
        .read_to_end(&mut raw)?;
    if compressed.len() as u64 > MAX_INDEX_BYTES || raw.len() as u64 > MAX_INDEX_BYTES {
        return Err(invalid("larger than 256 MiB"));
    }
    check_tabix_layout(&raw)?;
    tabix::io::Reader::new(&compressed[..]).read_index()
}

/// Walks the uncompressed tabix layout and fails when a count needs more bytes than are left:
/// n_ref, l_nm, each n_bin (8 bytes a bin at least), n_chunk (16), n_intv (8).
fn check_tabix_layout(raw: &[u8]) -> io::Result<()> {
    struct Cursor<'a>(&'a [u8]);
    impl Cursor<'_> {
        fn skip(&mut self, n: usize) -> io::Result<()> {
            if n > self.0.len() {
                return Err(invalid("truncated"));
            }
            self.0 = &self.0[n..];
            Ok(())
        }
        fn i32(&mut self) -> io::Result<i32> {
            let b = self.0.get(..4).ok_or_else(|| invalid("truncated"))?;
            let v = i32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            self.0 = &self.0[4..];
            Ok(v)
        }
        /// A count of items of `size` bytes each that must fit in what is left.
        fn count(&mut self, size: usize, what: &str) -> io::Result<usize> {
            let n = usize::try_from(self.i32()?).map_err(|_| invalid(&format!("negative {what}")))?;
            if n.checked_mul(size).is_none_or(|need| need > self.0.len()) {
                return Err(invalid(&format!("{what} {n} is more than the file holds")));
            }
            Ok(n)
        }
    }
    let mut c = Cursor(raw);
    if c.0.get(..4) != Some(&b"TBI\x01"[..]) {
        return Err(invalid("no TBI magic"));
    }
    c.skip(4)?;
    let n_ref = c.count(8, "n_ref")?;
    c.skip(24)?; // format, col_seq, col_beg, col_end, meta, skip
    let l_nm = c.count(1, "l_nm")?;
    c.skip(l_nm)?;
    for _ in 0..n_ref {
        let n_bin = c.count(8, "n_bin")?;
        for _ in 0..n_bin {
            c.skip(4)?; // bin
            let n_chunk = c.count(16, "n_chunk")?;
            c.skip(n_chunk * 16)?;
        }
        let n_intv = c.count(8, "n_intv")?;
        c.skip(n_intv * 8)?;
    }
    Ok(())
}

/// The longest decompressed VCF line we read (1 MiB). A personal VCF line is a few hundred bytes;
/// the bound keeps a crafted BGZF that inflates into one huge line from exhausting memory.
pub const MAX_LINE: u64 = 1 << 20;

/// `read_line` that refuses a line longer than `MAX_LINE`.
fn read_line_bounded<R: BufRead>(reader: &mut R, line: &mut String) -> io::Result<usize> {
    let n = reader.by_ref().take(MAX_LINE + 1).read_line(line)?;
    if n as u64 > MAX_LINE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a VCF line longer than 1 MiB",
        ));
    }
    Ok(n)
}

/// A reader the bgzf layer can seek in: a file, or a sealed blob.
pub trait ReadSeek: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeek for T {}

/// Extra sequences may accompany the primary assembly. None is a lookup target.
fn auxiliary_contig(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    if name.starts_with("CHRUN_")
        || name.ends_with("_RANDOM")
        || name.ends_with("_ALT")
        || name.starts_with("HLA-")
        || name == "CHREBV"
    {
        return true;
    }
    // Unplaced or unlocalised scaffolds in GenBank and RefSeq indexes.
    ["GL", "KI", "NW_", "NT_"].into_iter().any(|prefix| {
        name.strip_prefix(prefix).is_some_and(|id| {
            let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
            id.split_once('.')
                .map_or_else(|| digits(id), |(n, v)| digits(n) && digits(v))
        })
    })
}

/// A tabix query that is being read ([`VcfFile::query`]). It holds one line, however many the chunks have.
pub(crate) struct Query {
    name: String,
    start: i64,
    end: i64,
    chunks: std::vec::IntoIter<Chunk>,
    /// Where the chunk being read ends; None before the first and between two chunks.
    chunk_end: Option<bgzf::VirtualPosition>,
    head: LineHead,
    held: Option<std::vec::IntoIter<Record>>,
}

impl Query {
    /// The next record, in file order; None at the end. `file` is the one the query was made on, and no
    /// other query reads it in between: the place in the file is the file's.
    pub(crate) fn next(&mut self, file: &mut VcfFile) -> io::Result<Option<Record>> {
        if self.held.is_none() {
            let mut all = Vec::new();
            while let Some(rec) = self.read_one(file)? {
                all.push(rec);
            }
            self.held = Some(all.into_iter());
        }
        Ok(self.held.as_mut().and_then(Iterator::next))
    }

    fn read_one(&mut self, file: &mut VcfFile) -> io::Result<Option<Record>> {
        loop {
            let chunk_end = match self.chunk_end {
                Some(end) => end,
                None => {
                    let Some(chunk) = self.chunks.next() else {
                        return Ok(None);
                    };
                    file.reader.seek(chunk.start())?;
                    self.chunk_end = Some(chunk.end());
                    chunk.end()
                }
            };
            if file.reader.virtual_position() >= chunk_end || !self.head.read(&mut file.reader)? {
                self.chunk_end = None;
                continue;
            }
            if let Some(rec) = self.record() {
                return Ok(Some(rec));
            }
        }
    }

    /// The record of the line just read, when it answers the query.
    fn record(&self) -> Option<Record> {
        let head = &self.head;
        // CHROM, POS and the reach decide first, so a line the query does not need (another
        // record of the bin, however long or oddly encoded) is passed over and raises nothing.
        if head.is_header() || head.cols < 8 || head.chrom_over || head.chrom != self.name.as_bytes() {
            return None;
        }
        let pos = head.pos()?;
        // By reach: a structural variant sized by SVLEN ends past its own `end`.
        let (rec_end, reach) = head.end_and_reach(pos);
        if pos > self.end || reach < self.start {
            return None;
        }
        if head.raw_over {
            return Some(Record::unreadable(
                self.name.clone(),
                pos,
                rec_end,
                reach,
                head.breakend,
            ));
        }
        Record::parse(&String::from_utf8_lossy(&head.raw))
            .filter(|rec| rec.chrom == self.name && rec.pos <= self.end && rec.reach >= self.start)
    }
}

/// A bgzipped VCF opened with its tabix index.
pub struct VcfFile {
    reader: bgzf::io::Reader<Box<dyn ReadSeek>>,
    index: tabix::Index,
}

impl VcfFile {
    pub fn open(data: &Path, index: &Path) -> io::Result<VcfFile> {
        VcfFile::from_readers(File::open(data)?, File::open(index)?)
    }

    /// The same from readers: `data` is the bgzipped VCF (read in place, with seeks), `index` its .tbi.
    pub fn from_readers(data: impl Read + Seek + Send + 'static, index: impl Read) -> io::Result<VcfFile> {
        let index = read_tabix_from(index)?;
        let reader = bgzf::io::Reader::new(Box::new(data) as Box<dyn ReadSeek>);
        Ok(VcfFile { reader, index })
    }

    /// Opens and parses the header: a bgzipped text file that starts with `##fileformat=VCF` and has
    /// its `#CHROM` line.
    pub fn check_header(&mut self) -> io::Result<()> {
        self.reader.seek(bgzf::VirtualPosition::default())?;
        let mut line = String::new();
        let mut line_no = 0u64;
        let mut first = true;
        loop {
            line.clear();
            line_no += 1;
            let n = read_line_bounded(&mut self.reader, &mut line).map_err(|e| {
                if e.kind() == io::ErrorKind::InvalidData {
                    io::Error::new(io::ErrorKind::InvalidData, format!("line {line_no}: {e}"))
                } else {
                    e
                }
            })?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "no #CHROM header line"));
            }
            if first && !line.starts_with("##fileformat=VCF") {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "not a VCF: no ##fileformat line",
                ));
            }
            first = false;
            if line.starts_with("#CHROM") {
                return Ok(());
            }
            if !line.starts_with("##") {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "a data line before the #CHROM line",
                ));
            }
        }
    }

    fn index_names(&self) -> impl Iterator<Item = Option<&str>> {
        self.index.header().into_iter().flat_map(|header| {
            header
                .reference_sequence_names()
                .iter()
                .map(|name| std::str::from_utf8(name).ok())
        })
    }

    /// Validate the actual tabix names, even for VCFs without ##contig lines.
    pub(crate) fn check_chromosomes(&self) -> Result<(), &'static str> {
        let mut seen = HashSet::new();
        for name in self.index_names() {
            if let Some(chrom) = name.and_then(norm_chrom) {
                if !seen.insert(chrom) {
                    return Err("the tabix index lists one GRCh38 chromosome more than once");
                }
            } else if !name.is_some_and(auxiliary_contig) {
                return Err("the tabix index contains an unrecognised GRCh38 contig");
            }
        }
        Ok(())
    }

    /// A query for the records of contig `name` overlapping [start, end] (1-based, closed), read one at a
    /// time by [`Query::next`]. None when the index does not know the contig (pysam raised ValueError then).
    pub(crate) fn query(&self, name: &str, start: i64, end: i64) -> io::Result<Option<Query>> {
        let Some(id) = self
            .index
            .header()
            .and_then(|h| h.reference_sequence_names().get_index_of(name.as_bytes()))
        else {
            return Ok(None);
        };
        let to_pos = |p: i64| Position::try_from(usize::try_from(p.max(1)).unwrap_or(1)).unwrap_or(Position::MIN);
        let interval: Interval = (to_pos(start)..=to_pos(end.max(start))).into();
        Ok(Some(Query {
            name: name.to_string(),
            start,
            end,
            chunks: self.index.query(id, interval)?.into_iter(),
            chunk_end: None,
            head: LineHead::new(true),
            held: None,
        }))
    }

    /// Records of contig `name` overlapping [start, end] (1-based, closed). None when the index does
    /// not know the contig.
    pub fn fetch_contig(&mut self, name: &str, start: i64, end: i64) -> io::Result<Option<Vec<Record>>> {
        let Some(mut query) = self.query(name, start, end)? else {
            return Ok(None);
        };
        let mut out = Vec::new();
        while let Some(rec) = query.next(self)? {
            out.push(rec);
        }
        Ok(Some(out))
    }

    /// Hands each record of `chrom` overlapping [start, end] to `each` and keeps none: name by name
    /// ([`VcfFile::names_for`]), in file order.
    pub(crate) fn for_each(
        &mut self,
        chrom: &str,
        start: i64,
        end: i64,
        mut each: impl FnMut(Record),
    ) -> io::Result<()> {
        for name in self.names_for(chrom) {
            let Some(mut query) = self.query(&name, start, end)? else {
                continue;
            };
            while let Some(rec) = query.next(self)? {
                each(rec);
            }
        }
        Ok(())
    }

    /// Every one of `names` the index knows, fetched and merged in position order; empty when none is
    /// known. Older imports may write one chromosome as both `17` and `chr17`: taking only the first spelling
    /// it knows would let one record under that spelling hide every record under the other.
    pub fn fetch(&mut self, names: &[String], start: i64, end: i64) -> io::Result<Vec<Record>> {
        let mut out = Vec::new();
        for name in names {
            if let Some(records) = self.fetch_contig(name, start, end)? {
                out.extend(records);
            }
        }
        out.sort_by_key(|r| r.pos);
        Ok(out)
    }
    /// The index's own names for `chrom`: every sequence name it knows that is the same chromosome once
    /// normalised (`7`, `chr7`, `07`, `chr07`, `MT` for `chrM`).
    pub fn names_for(&self, chrom: &str) -> Vec<String> {
        let Some(want) = norm_chrom(chrom) else {
            return Vec::new();
        };
        let mut names: Vec<String> = self
            .index_names()
            .flatten()
            .filter(|name| norm_chrom(name).as_ref() == Some(&want))
            .map(str::to_string)
            .collect();
        // Only legacy imports can have aliases. Keep ties independent of the index order.
        names.sort_unstable();
        names
    }

    /// [`VcfFile::fetch`] under every name the index has for `chrom`.
    pub fn fetch_chrom(&mut self, chrom: &str, start: i64, end: i64) -> io::Result<Vec<Record>> {
        let names = self.names_for(chrom);
        self.fetch(&names, start, end)
    }
}

/// Bgzip `header` and `lines` (data lines in coordinate order) and build their tabix index.
/// Returns (vcf.gz bytes, .tbi bytes).
pub fn write_indexed(header: &[String], lines: &[String]) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut writer = bgzf::io::Writer::new(Vec::new());
    for h in header {
        writeln!(writer, "{h}")?;
    }
    let mut indexer = tabix::index::Indexer::default();
    indexer.set_header(HeaderBuilder::vcf().build());
    let mut start = writer.virtual_position();
    for line in lines {
        let rec = Record::parse(line)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("not a VCF line: {line}")))?;
        writeln!(writer, "{line}")?;
        let stop = writer.virtual_position();
        let p = |v: i64| {
            usize::try_from(v)
                .ok()
                .and_then(|v| Position::try_from(v).ok())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "position below 1"))
        };
        indexer.add_record(
            &rec.chrom,
            p(rec.pos)?,
            p(rec.end.max(rec.pos))?,
            Chunk::new(start, stop),
        )?;
        start = stop;
    }
    let data = writer.finish()?;
    let mut index_writer = tabix::io::Writer::new(Vec::new());
    index_writer.write_index(&indexer.build())?;
    let index = index_writer.into_inner().finish()?;
    Ok((data, index))
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read, Seek};

    use super::{MAX_LINE, Record, UNKNOWN_REACH, VcfFile, read_line_bounded, write_indexed};

    #[test]
    fn a_symbolic_allele_reaches_as_far_as_end_or_svlen_says() {
        let reach = |alt: &str, info: &str| {
            Record::parse(&format!("chr1\t1000\t.\tN\t{alt}\t50\tPASS\t{info}\tGT\t0/1")).map(|r| (r.end, r.reach))
        };
        assert_eq!(reach("<DEL>", "END=3000;SVLEN=-9000"), Some((3000, 3000)));
        // pysam's stop stays POS + len(REF) - 1; only the reach follows SVLEN.
        assert_eq!(reach("<DEL>", "SVTYPE=DEL;SVLEN=-1500"), Some((1000, 2500)));
        assert_eq!(reach("<DUP>,<DEL>", "SVLEN=200,-1500"), Some((1000, 2500)));
        assert_eq!(reach("<DEL>", "SVTYPE=DEL"), Some((1000, UNKNOWN_REACH)));
        assert_eq!(reach("A", "SVLEN=-1500"), Some((1000, 1000)));
        assert_eq!(reach("<NON_REF>", "."), Some((1000, 1000)));
        // An END short of the REF bases does not shorten the reach.
        let short = Record::parse("chr1\t1000\t.\tTA\tT\t50\tPASS\tEND=1000\tGT\t0/1");
        assert_eq!(short.map(|r| (r.end, r.reach)), Some((1000, 1001)));
        // A missing or unrepresentable length of a symbolic allele leaves its reach unknown; a sequence
        // allele's `.` does not.
        assert_eq!(reach("<DUP>,<DEL>", "SVLEN=100,."), Some((1000, UNKNOWN_REACH)));
        assert_eq!(reach("A,<DEL>", "SVLEN=.,-1500"), Some((1000, 2500)));
        assert_eq!(
            reach("<DEL>", "SVLEN=-9223372036854775808"),
            Some((1000, UNKNOWN_REACH))
        );
        assert_eq!(reach("<DUP>,<DEL>", "SVLEN=-1500"), Some((1000, 2500)));
    }

    #[test]
    fn a_line_past_the_bound_is_refused() {
        let ok = format!("{}\n", "a".repeat(MAX_LINE as usize - 1));
        let mut line = String::new();
        assert_eq!(
            read_line_bounded(&mut ok.as_bytes(), &mut line).ok(),
            Some(MAX_LINE as usize)
        );
        let long = "a".repeat(MAX_LINE as usize + 10);
        line.clear();
        assert!(read_line_bounded(&mut long.as_bytes(), &mut line).is_err());
    }

    /// Counts the bytes read of a file.
    struct Counted(io::Cursor<Vec<u8>>, std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl Read for Counted {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.0.read(buf)?;
            self.1.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
            Ok(n)
        }
    }

    impl Seek for Counted {
        fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
            self.0.seek(to)
        }
    }

    #[test]
    fn a_query_hands_out_its_first_record_before_it_has_read_the_chunk() -> io::Result<()> {
        let header = [
            "##fileformat=VCFv4.2".to_string(),
            "#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO".to_string(),
        ];
        // 4,000 deletions over one site, with names that do not compress away
        let lines: Vec<String> = (0..4_000_u64)
            .map(|i| {
                let name: String = (0..16)
                    .map(|k| format!("{:016x}", (i * 16 + k).wrapping_mul(0x9e37_79b9_7f4a_7c15)))
                    .collect();
                format!("chr1\t{}\t{name}\tN\t<DEL>\t.\tPASS\tSVLEN=-9000", 1_000 + i)
            })
            .collect();
        let (data, index) = write_indexed(&header, &lines)?;
        let (size, read) = (data.len(), std::sync::Arc::default());
        let mut file = VcfFile::from_readers(Counted(io::Cursor::new(data), std::sync::Arc::clone(&read)), &index[..])?;
        let mut query = file
            .query("chr1", 6_000, 6_000)?
            .ok_or_else(|| io::Error::other("chr1 is not in the index"))?;
        let first = query.next(&mut file)?.ok_or_else(|| io::Error::other("no record"))?;
        assert_eq!(first.pos, 1_000);
        let after_one = read.load(std::sync::atomic::Ordering::Relaxed);
        assert!(after_one < size / 2, "{after_one} of {size} bytes read for one record");
        let mut n = 1;
        while query.next(&mut file)?.is_some() {
            n += 1;
        }
        assert_eq!(n, 4_000);
        assert_eq!(file.fetch_chrom("chr1", 6_000, 6_000)?.len(), 4_000);
        Ok(())
    }
}
