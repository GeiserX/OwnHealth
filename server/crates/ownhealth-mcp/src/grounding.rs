//! Grounding for `propose` (ingestion.md 7.2, ROADMAP v0.2): a proposed value counts only where the
//! agent says it is. The analyte's own cell starts at the matched proposed name sequence on the
//! line and ends at the next analyte's name after a value (`Glucosa <0,5 mg/dL Creatinina 0,5 mg/dL`
//! holds two), and, when the agent gives a `bbox`, also inside that box (`ownhealth_ocr::grounding`).
//! A box never replaces the name: the same number printed under another analyte grounds nothing,
//! however large the box, and neither does the right row outside the claimed box. Numbers inside the
//! matched name span (`25` in `Vitamin 25 OH D`, `A1c` in `Hb A1c`) belong to the name, never the
//! value.

use ownhealth_ingest_pdf::Word;
use ownhealth_ingest_pdf::classify::fold;
use ownhealth_ocr::grounding::occurrences;

/// Where a proposed value sits on the page, and whether the row there reads as proposed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Located {
    /// The value's words, widened to the name words on its line.
    pub bbox: [f64; 4],
    /// None when the row on the page reads as proposed. Otherwise what differs: `name` (the line
    /// misses a word of the proposed name: LDL against HDL), `comparator` (`<0,5` against 0.5) or
    /// `unit` (mg/dL against mmol/L). The location stays, for a person to compare by hand.
    pub mismatch: Option<&'static str>,
}

/// The box of `value` on this page's words, widened to the name words on its line; None when the
/// page does not show it under that name as proposed, or not inside `near` when a box is claimed.
pub fn ground_row(
    words: &[Word],
    name: &str,
    value: &str,
    unit: Option<&str>,
    near: Option<[f64; 4]>,
) -> Option<[f64; 4]> {
    locate_row(words, name, value, unit, near)
        .filter(|l| l.mismatch.is_none())
        .map(|l| l.bbox)
}

/// Locating a number is not verifying a result: this finds where `value` is printed in the cell
/// right after the matched proposed name sequence (inside `near` when a box is claimed), then
/// checks that the cell reads as proposed. The comparator must match, and a unit printed beside the
/// value must be the proposed one. When the proposed name does not appear as a sequence on a line,
/// a partial name word before the value still keeps the location with a `name` mismatch for manual
/// comparison. The best location wins: one that reads as proposed, then the one sharing the most
/// name words.
pub fn locate_row(
    words: &[Word],
    name: &str,
    value: &str,
    unit: Option<&str>,
    near: Option<[f64; 4]>,
) -> Option<Located> {
    let want_seq = tokens(name);
    if want_seq.is_empty() {
        return None;
    }
    let want_partial = name_tokens(name);
    let mut best: Option<(Located, usize)> = None;
    let mut record = |located: Located, matched: usize| {
        let better = best.is_none_or(|(l, s)| (located.mismatch.is_none(), matched) > (l.mismatch.is_none(), s));
        if better {
            best = Some((located, matched));
        }
    };

    for line in lines(words) {
        let spans = name_spans(&line, &want_seq);
        if !spans.is_empty() {
            for (name_start, name_end) in spans {
                let end = cell_end(&line, name_end);
                let value_slice = &line[name_end..end];
                let value_words: Vec<Word> = value_slice.iter().map(|w| (*w).clone()).collect();
                // every place the value is printed in the cell: a first one that reads otherwise
                // (`<0,5` before `0,5`) must not hide a later one that reads as proposed
                for hit in occurrences(&value_words, value, unit, near) {
                    // a tall word can join two printed rows into one line: the value must share a
                    // row with every word of the name itself, not only with the grouped line
                    let same_row = line[name_start..name_end].iter().all(|n| same_line(&n.bbox, &hit));
                    let mismatch = if same_row {
                        reads_as_proposed(value_slice, &hit, value, unit)
                    } else {
                        Some("name")
                    };
                    let bbox = union_words(&line[name_start..name_end], hit);
                    record(Located { bbox, mismatch }, want_seq.len());
                }
            }
            continue;
        }

        // The proposed name was not found as a sequence on this line: if a name word appears
        // before the value in its cell, report a `name` mismatch with its location.
        for (i, w) in line.iter().enumerate() {
            if !tokens(&w.text).iter().any(|t| want_partial.contains(t)) {
                continue;
            }
            let end = cell_end(&line, i + 1);
            let value_slice = &line[i + 1..end];
            let value_words: Vec<Word> = value_slice.iter().map(|w| (*w).clone()).collect();
            for hit in occurrences(&value_words, value, unit, near) {
                let start = partial_cell_start(&line, i);
                let names: Vec<&Word> = line[start..=i]
                    .iter()
                    .copied()
                    .filter(|w| tokens(&w.text).iter().any(|t| want_partial.contains(t)))
                    .collect();
                let mut seen: Vec<String> = names
                    .iter()
                    .flat_map(|w| tokens(&w.text))
                    .filter(|t| want_partial.contains(t))
                    .collect();
                seen.sort();
                seen.dedup();
                let bbox = union_words(&names, hit);
                record(
                    Located {
                        bbox,
                        mismatch: Some("name"),
                    },
                    seen.len(),
                );
            }
        }
    }
    best.map(|(l, _)| l)
}

/// Every occurrence of `want` as a contiguous, word-boundary-aligned token sequence on `line`,
/// returned as half-open word index spans `name_start..name_end`.
fn name_spans(line: &[&Word], want: &[String]) -> Vec<(usize, usize)> {
    if want.is_empty() {
        return Vec::new();
    }
    let mut toks: Vec<(String, usize)> = Vec::new();
    for (word_idx, w) in line.iter().enumerate() {
        for t in tokens(&w.text) {
            toks.push((t, word_idx));
        }
    }
    if toks.len() < want.len() {
        return Vec::new();
    }
    let mut spans = Vec::new();
    for start in 0..=toks.len() - want.len() {
        let end = start + want.len();
        let starts_word = start == 0 || toks[start - 1].1 != toks[start].1;
        let ends_word = end == toks.len() || toks[end - 1].1 != toks[end].1;
        if starts_word && ends_word && toks[start..end].iter().zip(want).all(|((t, _), w)| t == w) {
            spans.push((toks[start].1, toks[end - 1].1 + 1));
        }
    }
    spans
}

/// Whether `line[i]` is a label word that can start a new analyte: starts with a letter, reads as
/// no unit, flag or range, and is not joined to a unit by a slash (`x10^3 / µL`).
fn is_label(line: &[&Word], read: &[Printed<'_>], i: usize) -> bool {
    let text = line[i].text.trim();
    text.starts_with(char::is_alphabetic)
        && !inside_split_note(line, i)
        && matches!(read[i], Printed::Other(_))
        && !matches!(read.get(i + 1), Some(Printed::Unit(u)) if u.starts_with('/'))
        && !(i > 0 && matches!(read.get(i - 1), Some(Printed::Unit(u)) if u.ends_with('/')))
}

/// Index where the cell whose matched name ends at `name_end` stops: the first label word printed
/// after a value of this analyte, or the end of the line.
fn cell_end(line: &[&Word], name_end: usize) -> usize {
    let tail = &line[name_end..];
    let read: Vec<Printed<'_>> = tail.iter().map(|w| classify(w.text.trim())).collect();
    let mut valued = false;
    for (i, w) in tail.iter().enumerate() {
        let text = w.text.trim();
        if is_label(tail, &read, i) && valued {
            return name_end + i;
        }
        valued |= read[i] == Printed::Range || text.starts_with(|c: char| c.is_ascii_digit());
    }
    line.len()
}

/// Start index of the cell that holds `anchor_idx` on `line`, used only for partial-name mismatch
/// boxes when the full proposed name sequence is absent.
fn partial_cell_start(line: &[&Word], anchor_idx: usize) -> usize {
    let prefix = &line[..=anchor_idx];
    let read: Vec<Printed<'_>> = prefix.iter().map(|w| classify(w.text.trim())).collect();
    let (mut start, mut labelled, mut valued) = (0, false, false);
    for (i, w) in prefix.iter().enumerate() {
        let label = is_label(prefix, &read, i);
        if label && valued {
            start = i;
            valued = false;
        }
        labelled |= label;
        valued |= labelled && (read[i] == Printed::Range || w.text.trim().starts_with(|c: char| c.is_ascii_digit()));
    }
    start
}

fn union_words(names: &[&Word], hit: [f64; 4]) -> [f64; 4] {
    names.iter().fold(hit, |b, w| {
        [
            b[0].min(w.bbox[0]),
            b[1].min(w.bbox[1]),
            b[2].max(w.bbox[2]),
            b[3].max(w.bbox[3]),
        ]
    })
}

/// Visible words grouped into lines (vertical overlap of at least half the smaller height), each
/// sorted left to right.
fn lines(words: &[Word]) -> Vec<Vec<&Word>> {
    let mut sorted: Vec<&Word> = words.iter().filter(|w| w.hidden.is_none()).collect();
    sorted.sort_by(|a, b| a.bbox[1].total_cmp(&b.bbox[1]));
    let mut out: Vec<Vec<&Word>> = Vec::new();
    for w in sorted {
        let line = out.iter_mut().find(|l| l.iter().any(|o| same_line(&o.bbox, &w.bbox)));
        match line {
            Some(l) => l.push(w),
            None => out.push(vec![w]),
        }
    }
    for l in &mut out {
        l.sort_by(|a, b| a.bbox[0].total_cmp(&b.bbox[0]));
    }
    out
}

/// The comparator a printed or proposed value starts with, spelled one way: the leading symbols read
/// by the shared rules (`=<` is `<=`, `≥` is `>=`), so a lab's spelling never counts as a difference.
fn comparator(text: &str) -> Option<&'static str> {
    let t = text.trim();
    let end = t.find(|c: char| !"<>=≤≥".contains(c)).unwrap_or(t.len());
    ownhealth_core::titre::normalize_comparator(&t[..end])
}

/// Whether the words at `hit` read as `value` and `unit`: None when they do, else what differs.
/// Only the words of the analyte's value cell (`cell_words`, sorted left to right) are read.
fn reads_as_proposed(cell_words: &[&Word], hit: &[f64; 4], value: &str, unit: Option<&str>) -> Option<&'static str> {
    let first = cell_words.iter().position(|w| w.bbox[0] >= hit[0] - 0.01)?;
    let printed = read_printed(cell_words, first, value.split_whitespace().count().max(1));
    if printed.comparator != comparator(value) {
        return Some("comparator");
    }
    let unit = unit.map(str::trim).filter(|u| !u.is_empty())?;
    let after = printed.after();
    match units_shown(&after) {
        // no unit printed: a plain proposal stands, but a method note (`mg/dL (calc)`) needs the page,
        // which shows it only as a note printed alone (`(calc)` on a ratio)
        Some(shown) if shown.is_empty() => (ownhealth_normalize::units::method_note(unit).is_some()
            && !note_alone(&after).is_some_and(|method| same_unit(("", Some(method)), unit)))
        .then_some("unit"),
        Some(shown) => (!shown.iter().any(|(u, method)| same_unit((u, *method), unit))).then_some("unit"),
        // the page cannot settle the unit: a person compares
        None => Some("unit"),
    }
}

/// A printed value as the page shows it: the comparator before it (printed apart or glued) and
/// every word after it, with each method note made one word ([`join_notes`]).
struct PrintedRow {
    comparator: Option<&'static str>,
    words: Vec<String>,
}

impl PrintedRow {
    /// The words after the value, each read once.
    fn after(&self) -> Vec<Printed<'_>> {
        self.words.iter().map(|w| classify(w)).collect()
    }
}

/// What one word printed after a value is.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Printed<'a> {
    /// A bound, a comparator or a dash of the reference range: `70-100`, `<100`, `70`, `–`.
    Range,
    /// A printed flag: `H`, `*`, `↑`.
    Flag,
    /// A date printed with slashes, such as the collection date after the range: `03/14/2026`.
    Date,
    /// `L`: a low flag or litre. Alone it never shows a unit (see [`units_shown`]).
    FlagOrLitre,
    /// A unit or a piece of one: `mg/dL`, `mg`, `/`, `/µL`, `%`.
    Unit(&'a str),
    Other(&'a str),
}

/// Read the words of a line from the value at `line[first]` (`n` words long) on.
fn read_printed(line: &[&Word], first: usize, n: usize) -> PrintedRow {
    let printed = line[first].text.as_str();
    // a comparator printed apart (`< 0,5`) sits just left of the value
    let apart = first
        .checked_sub(1)
        .map(|i| line[i].text.trim())
        .filter(|t| !t.is_empty() && t.chars().all(|c| "<>=≤≥".contains(c)))
        .and_then(comparator);
    // a numeric value may carry a suffix (92H, 92g) in the same word
    let glued = printed.trim().trim_start_matches(|c: char| "<>=≤≥+-~ ".contains(c));
    let suffix = glued.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == ',');
    let words: Vec<&str> = std::iter::once(suffix)
        .filter(|s| !s.is_empty() && s.len() < glued.len())
        .chain(line.iter().skip(first + n).map(|w| w.text.trim()))
        .filter(|t| !t.is_empty())
        .collect();
    PrintedRow {
        comparator: apart.or_else(|| comparator(printed)),
        words: join_notes(&words),
    }
}

/// Whether `c` is a character the note reading folds to `bracket` (`(` or `)`): fullwidth, small and
/// superscript parentheses count, as they do in `units::method_note`.
fn folds_to(c: char, bracket: &str) -> bool {
    ownhealth_normalize::units::fold_unit(c.encode_utf8(&mut [0; 4])) == bracket
}

/// A unit as written, split into the unit and the method its note names: `mg/dL (calc)` is
/// (`mg/dL`, calculated), `(calc)` alone is (``, calculated), `mg/dL` is (`mg/dL`, none).
fn split_note(text: &str) -> (&str, Option<&'static str>) {
    let text = text.trim();
    let method = ownhealth_normalize::units::method_note(text);
    let open = method.and_then(|_| text.char_indices().rev().find(|&(_, c)| folds_to(c, "(")));
    match (method, open) {
        (Some(method), Some((i, _))) => (text[..i].trim_end(), Some(method)),
        _ => (text, None),
    }
}

/// The words after a value with each method note made one word, so every reader below sees a note
/// the same way: a note the text layer split (`(`, `calc`, `)`) is joined, and a note glued before a
/// unit (`(calc)mg/dL`) is cut off it.
fn join_notes(words: &[&str]) -> Vec<String> {
    use ownhealth_normalize::units::method_note;
    let opens = |w: &str| w.chars().next().is_some_and(|c| folds_to(c, "("));
    let closes = |w: &str| w.chars().any(|c| folds_to(c, ")"));
    let mut out = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let word = words[i];
        if opens(word) && !closes(word) {
            let close = (i + 1..words.len().min(i + 4)).find(|&j| closes(words[j]));
            if let Some(j) = close {
                let joined = words[i..=j].concat();
                if method_note(&joined).is_some() {
                    out.push(joined);
                    i = j + 1;
                    continue;
                }
            }
        }
        if opens(word)
            && let Some((k, c)) = word.char_indices().find(|&(_, c)| folds_to(c, ")"))
        {
            let (note, rest) = word.split_at(k + c.len_utf8());
            if !rest.trim().is_empty() && method_note(note).is_some() {
                out.push(note.to_string());
                out.push(rest.trim().to_string());
                i += 1;
                continue;
            }
        }
        out.push(word.to_string());
        i += 1;
    }
    out
}

/// Whether `line[i]` is a word inside a method note the text layer split (`calc` in `(`, `calc`,
/// `)`): it belongs to the value's unit cell, never starts a label.
fn inside_split_note(line: &[&Word], i: usize) -> bool {
    let text = |k: usize| line[k].text.trim();
    (i.saturating_sub(2)..i).any(|a| {
        (i..line.len().min(a + 4)).any(|b| {
            let joined: String = (a..=b).map(text).collect();
            folds_to(joined.chars().next().unwrap_or(' '), "(")
                && ownhealth_normalize::units::method_note(&joined).is_some()
        })
    })
}

/// A date printed with slashes: three groups of digits, the first and last of one to four and the
/// middle one of one or two (`03/14/2026`, `3/14/26`, `2026/3/14`). It is not checked against the
/// calendar: the only question here is whether the word can be a unit, and none is spelled that way.
fn is_slash_date(text: &str) -> bool {
    let digits =
        |part: &str, max: usize| !part.is_empty() && part.len() <= max && part.bytes().all(|b| b.is_ascii_digit());
    let parts: Vec<&str> = text.split('/').collect();
    matches!(parts.as_slice(), [a, b, c] if digits(a, 4) && digits(b, 2) && digits(c, 4))
}

fn classify(text: &str) -> Printed<'_> {
    use ownhealth_normalize::text::{looks_like_range, printed_flag_code};

    // a flag stays a flag with a method note glued to it (`L(calc)`, `H(calc)`): the note is no
    // evidence of a unit, so the flag and litre rules read the word without it
    let bare = split_note(text).0;
    if bare == "L" {
        Printed::FlagOrLitre
    } else if looks_like_range(text)
        || comparator(text).is_some()
        || matches!(text, "-" | "–" | "—")
        || text.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | ','))
    {
        Printed::Range
    } else if !matches!(bare, "h" | "l") && printed_flag_code(Some(bare)).is_some() {
        Printed::Flag
    } else if is_slash_date(text) {
        // before the rule below, which reads any word with a slash as a unit
        Printed::Date
    } else if ownhealth_normalize::units::read_unit(Some(text), ownhealth_normalize::units::UnitOrigin::DisplayUcum)
        .is_some()
        || text.contains(['/', '%'])
    {
        Printed::Unit(text)
    } else {
        Printed::Other(text)
    }
}

/// The units the words after a value can show: none, one, or two when an `L` starts a unit that
/// may also be a low flag before the rest (`L / min`: `L/min` or `/min`). Ranges and flags are
/// skipped, and so is a method note before the unit, which joins it; the first unit ends the
/// search, and so does other text. None when the page cannot settle
/// the unit: a bare `L` (a low flag or litre) with no unit after it. A bare `L` never shows litre, so
/// it never makes a proposal match.
fn units_shown(after: &[Printed<'_>]) -> Option<Vec<Shown>> {
    let mut shown = Vec::new();
    let mut bare_l = false;
    // a method note printed before the unit (`(calc) mg/dL`) belongs to it, as one after it does
    let mut lead_note: Option<&'static str> = None;
    // the unit with its note set aside: glued to it, printed right after it, or printed before it
    let noted = |after: &[Printed<'_>], unit: String, next: usize, lead: Option<&'static str>| -> Shown {
        let (unit, glued) = split_note(&unit);
        (unit.to_string(), glued.or_else(|| note_after(after, next)).or(lead))
    };
    for (i, word) in after.iter().enumerate() {
        match word {
            Printed::Range | Printed::Flag | Printed::Date => {}
            Printed::Other(note)
                if shown.is_empty()
                    && lead_note.is_none()
                    && ownhealth_normalize::units::method_note(note).is_some() =>
            {
                lead_note = ownhealth_normalize::units::method_note(note);
            }
            Printed::FlagOrLitre => {
                // a compound joined by a slash is a unit; the loop reads on as if the `L` were a flag.
                // A note after a bare `L` is no evidence that the `L` is a unit.
                let (compound, next) = assemble(after, i);
                if next > i + 1 {
                    shown.push(noted(after, compound, next, lead_note));
                } else {
                    bare_l = true;
                }
            }
            Printed::Unit(_) => {
                let (unit, next) = assemble(after, i);
                shown.push(noted(after, unit, next, lead_note));
                break;
            }
            // other text starts a unit only when a slash joins it to one (`x10^3 / µL`)
            Printed::Other(_) if matches!(after.get(i + 1), Some(Printed::Unit(u)) if u.starts_with('/')) => {
                let (unit, next) = assemble(after, i);
                shown.push(noted(after, unit, next, lead_note));
                break;
            }
            Printed::Other(_) => break,
        }
    }
    (!bare_l || !shown.is_empty()).then_some(shown)
}

/// The unit that starts at `after[start]`, put back together: OCR keeps the words a lab spaced
/// apart (`mg / dL`), and a `/` joins the unit words on both sides of it. A range or a flag is never
/// part of a unit. Returns the unit and the index after it.
fn assemble(after: &[Printed<'_>], start: usize) -> (String, usize) {
    let text = |p: &Printed<'_>| match *p {
        Printed::Unit(t) | Printed::Other(t) => Some(t.to_string()),
        Printed::FlagOrLitre => Some("L".to_string()),
        Printed::Range | Printed::Flag | Printed::Date => None,
    };
    let mut unit = text(&after[start]).unwrap_or_default();
    let mut next = start + 1;
    while let Some(part) = after.get(next).and_then(|p| text(p).map(|t| (p, t))) {
        let joins = unit.ends_with('/') || matches!(part.0, Printed::Unit(u) if u.starts_with('/'));
        if !joins {
            break;
        }
        unit.push_str(&part.1);
        next += 1;
    }
    (unit, next)
}

/// A unit the page shows, and the method its note names when one is printed with it.
type Shown = (String, Option<&'static str>);

/// The method of a note printed apart right after a unit already read (`mg/dL (calc)`): the note
/// belongs to the unit. Only a word already read as a unit takes one.
fn note_after(after: &[Printed<'_>], next: usize) -> Option<&'static str> {
    match after.get(next) {
        Some(Printed::Other(note)) => ownhealth_normalize::units::method_note(note),
        _ => None,
    }
}

/// A method note printed alone where the unit would be (`(calc)` on a ratio), after any range or
/// flag: the page shows the note and no unit. A unit printed after the note is a unit shown.
fn note_alone(after: &[Printed<'_>]) -> Option<&'static str> {
    if after.iter().any(|p| matches!(p, Printed::Unit(_))) {
        return None;
    }
    match after
        .iter()
        .find(|p| !matches!(p, Printed::Range | Printed::Flag | Printed::Date))?
    {
        Printed::Other(note) => ownhealth_normalize::units::method_note(note),
        _ => None,
    }
}

/// Two spellings of one unit (`page` as shown, with the method of its note set aside, and `proposed`
/// as the agent wrote it): the same UCUM code, or the same letters once folded, compared without any
/// note. A method note in the proposed unit (`mg/dL (calc)`) says how the value was obtained, so it
/// grounds only where the page prints the same note.
fn same_unit(page: (&str, Option<&str>), proposed: &str) -> bool {
    let (proposed, method) = split_note(proposed);
    if method.is_some() && method != page.1 {
        return false;
    }
    let (a, b) = (page.0, proposed);
    let fold_unit = |s: &str| -> String {
        fold(s)
            .replace(['µ', 'μ'], "u")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect()
    };
    match (
        ownhealth_normalize::units::read_unit(Some(a), ownhealth_normalize::units::UnitOrigin::DisplayUcum),
        ownhealth_normalize::units::read_unit(Some(b), ownhealth_normalize::units::UnitOrigin::DisplayUcum),
    ) {
        (Some(x), Some(y)) => x == y,
        _ => fold_unit(a) == fold_unit(b),
    }
}

fn tokens(s: &str) -> Vec<String> {
    fold(s)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(String::from)
        .collect()
}

/// The name's words; one-letter ones only when that is all the name has (`K`, `Na`, `Hb A1c`).
fn name_tokens(name: &str) -> Vec<String> {
    let all = tokens(name);
    let long: Vec<String> = all.iter().filter(|t| t.chars().count() > 1).cloned().collect();
    if long.is_empty() { all } else { long }
}

fn same_line(a: &[f64; 4], b: &[f64; 4]) -> bool {
    a[3].min(b[3]) - a[1].max(b[1]) > 0.5 * (a[3] - a[1]).min(b[3] - b[1])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(text: &str, x0: f64, y0: f64, x1: f64) -> Word {
        Word {
            text: text.into(),
            bbox: [x0, y0, x1, y0 + 10.0],
            font: String::new(),
            size: 9.0,
            bold: false,
            hidden: None,
        }
    }

    fn page() -> Vec<Word> {
        vec![
            w("Glucosa", 56.0, 150.0, 100.0),
            w("92", 300.0, 150.0, 312.0),
            w("mg/dL", 330.0, 150.0, 360.0),
            w("Leucocitos", 56.0, 166.0, 110.0),
            w("5,8", 300.0, 166.0, 315.0),
        ]
    }

    /// A method note says how a value was obtained: a proposed `mg/dL (calc)` grounds only where the
    /// page prints the note, apart or glued. A page's note adds nothing a plain proposal claims.
    #[test]
    fn a_method_note_in_the_proposed_unit_must_be_on_the_page() {
        let line = |unit: &[&str]| {
            let mut words = vec![w("LDL", 56.0, 150.0, 80.0), w("100", 300.0, 150.0, 315.0)];
            words.extend(unit.iter().enumerate().map(|(i, u)| {
                let x = 330.0 + 40.0 * i as f64;
                w(u, x, 150.0, x + 35.0)
            }));
            words
        };
        let grounds = |page: &[Word], unit: &str| ground_row(page, "LDL", "100", Some(unit), None).is_some();
        let plain = line(&["mg/dL"]);
        assert!(grounds(&plain, "mg/dL"));
        assert!(!grounds(&plain, "mg/dL (calc)"));
        for noted in [line(&["mg/dL", "(calc)"]), line(&["mg/dL(calc)"])] {
            assert!(grounds(&noted, "mg/dL (calc)"));
            assert!(grounds(&noted, "mg/dL"));
            assert!(!grounds(&noted, "mmol/L (calc)"));
        }
    }

    /// A page that prints no unit for the value cannot show a method note: a plain proposal keeps the
    /// missing-unit fallback, a proposed `mg/dL (calc)` does not ground.
    #[test]
    fn a_page_with_no_unit_never_grounds_a_method_note() {
        let page = [w("LDL", 56.0, 150.0, 80.0), w("100", 300.0, 150.0, 315.0)];
        assert!(ground_row(&page, "LDL", "100", Some("mg/dL"), None).is_some());
        assert!(ground_row(&page, "LDL", "100", Some("mg/dL (calc)"), None).is_none());
    }

    /// A note printed after a low flag `L` is no evidence that the `L` is litre: neither a proposed
    /// `L` nor `L (calc)` grounds on it.
    #[test]
    fn a_note_after_a_low_flag_never_shows_litre() {
        let apart = vec![
            w("LDL", 56.0, 150.0, 80.0),
            w("100", 300.0, 150.0, 315.0),
            w("L", 330.0, 150.0, 336.0),
            w("(calc)", 345.0, 150.0, 375.0),
        ];
        let glued = vec![
            w("LDL", 56.0, 150.0, 80.0),
            w("100", 300.0, 150.0, 315.0),
            w("L(calc)", 330.0, 150.0, 365.0),
        ];
        let value_glued = vec![w("LDL", 56.0, 150.0, 80.0), w("100L(calc)", 300.0, 150.0, 350.0)];
        // the note in any parentheses the note reading folds (fullwidth, small, superscript) is the
        // same note
        let variant = |note: &str| {
            vec![
                w("LDL", 56.0, 150.0, 80.0),
                w("100", 300.0, 150.0, 315.0),
                w(&format!("L{note}"), 330.0, 150.0, 365.0),
            ]
        };
        let fullwidth = variant("\u{ff08}calc\u{ff09}");
        let small = variant("\u{fe59}calc\u{fe5a}");
        let superscript = variant("\u{207d}calc\u{207e}");
        for page in [apart, glued, value_glued, fullwidth, small, superscript] {
            assert!(ground_row(&page, "LDL", "100", Some("L"), None).is_none());
            assert!(ground_row(&page, "LDL", "100", Some("L (calc)"), None).is_none());
        }
        // a real unit keeps its note, glued or apart, and a high flag glued to a note is a flag
        let unit = |words: &[&str]| {
            let mut page = vec![w("LDL", 56.0, 150.0, 80.0), w("100", 300.0, 150.0, 315.0)];
            page.extend(words.iter().enumerate().map(|(i, t)| {
                let x = 330.0 + 50.0 * i as f64;
                w(t, x, 150.0, x + 45.0)
            }));
            page
        };
        for page in [
            unit(&["mg/dL(calc)"]),
            unit(&["mg/dL", "(calc)"]),
            unit(&["H(calc)", "mg/dL"]),
        ] {
            assert!(ground_row(&page, "LDL", "100", Some("mg/dL"), None).is_some());
        }
        for page in [unit(&["mg/dL(calc)"]), unit(&["mg/dL", "(calc)"])] {
            assert!(ground_row(&page, "LDL", "100", Some("mg/dL (calc)"), None).is_some());
        }
    }

    /// A unitless result whose page prints the note alone (`(calc)` on a ratio): the faithful `(calc)`
    /// grounds, a real unit with the note does not, and a plain unit keeps the missing-unit fallback.
    #[test]
    fn a_note_printed_alone_grounds_the_same_note_alone() {
        let page = [
            w("Ratio", 56.0, 150.0, 85.0),
            w("3.5", 300.0, 150.0, 315.0),
            w("(calc)", 330.0, 150.0, 360.0),
        ];
        assert!(ground_row(&page, "Ratio", "3.5", Some("(calc)"), None).is_some());
        assert!(ground_row(&page, "Ratio", "3.5", Some("mg/dL (calc)"), None).is_none());
        assert!(ground_row(&page, "Ratio", "3.5", Some("mg/dL"), None).is_some());
        // a unit printed after the note: the page shows a unit, not the note alone
        let unit_after = [
            w("Ratio", 56.0, 150.0, 85.0),
            w("3.5", 300.0, 150.0, 315.0),
            w("(calc)", 330.0, 150.0, 360.0),
            w("mg/dL", 370.0, 150.0, 400.0),
        ];
        assert!(ground_row(&unit_after, "Ratio", "3.5", Some("(calc)"), None).is_none());
        // and that unit is the one shown: a plain proposal compares against it, and the note before
        // it belongs to it
        assert!(ground_row(&unit_after, "Ratio", "3.5", Some("mg/dL"), None).is_some());
        assert!(ground_row(&unit_after, "Ratio", "3.5", Some("mg/dL (calc)"), None).is_some());
        assert!(ground_row(&unit_after, "Ratio", "3.5", Some("mL/min"), None).is_none());
        assert!(ground_row(&unit_after, "Ratio", "3.5", Some("mmol/L (calc)"), None).is_none());
    }

    /// A page row with these words after `LDL 100`, spaced apart.
    fn ldl_row(words: &[&str]) -> Vec<Word> {
        let mut page = vec![w("LDL", 56.0, 150.0, 80.0), w("100", 300.0, 150.0, 315.0)];
        page.extend(words.iter().enumerate().map(|(i, t)| {
            let x = 330.0 + 40.0 * i as f64;
            w(t, x, 150.0, x + 35.0)
        }));
        page
    }

    fn grounds_ldl(words: &[&str], unit: &str) -> bool {
        ground_row(&ldl_row(words), "LDL", "100", Some(unit), None).is_some()
    }

    /// A note printed before a unit no reading reads (`(calc) AU/mL`) is set aside: the unit alone is
    /// compared with a plain proposal, the note with a noted one.
    #[test]
    fn a_note_before_an_unread_unit_is_set_aside() {
        let page = ["(calc)", "AU/mL"];
        assert!(grounds_ldl(&page, "AU/mL"));
        assert!(grounds_ldl(&page, "AU/mL (calc)"));
        assert!(!grounds_ldl(&page, "kAU/mL"));
    }

    /// A note glued before the unit (`(calc)mg/dL`) is the unit's note, as one glued after it is.
    #[test]
    fn a_note_glued_before_the_unit_is_its_note() {
        let page = ["(calc)mg/dL"];
        assert!(grounds_ldl(&page, "mg/dL"));
        assert!(grounds_ldl(&page, "mg/dL (calc)"));
        assert!(!grounds_ldl(&page, "mmol/L"));
        assert!(!grounds_ldl(&page, "mmol/L (calc)"));
    }

    /// A note the text layer split into words (`(`, `calc`, `)`) is joined before the unit check.
    #[test]
    fn a_note_split_into_words_is_joined() {
        for page in [
            &["mg/dL", "(", "calc", ")"][..],
            &["mg/dL", "(calc", ")"][..],
            &["mg/dL", "(", "calc)"][..],
        ] {
            assert!(grounds_ldl(page, "mg/dL (calc)"), "{page:?}");
            assert!(grounds_ldl(page, "mg/dL"), "{page:?}");
            assert!(!grounds_ldl(page, "mmol/L (calc)"), "{page:?}");
        }
    }

    #[test]
    fn a_value_needs_its_name_on_the_line_before_it() {
        let p = page();
        assert_eq!(
            ground_row(&p, "Leucocitos", "5.8", None, None),
            Some([56.0, 166.0, 315.0, 176.0])
        );
        assert_eq!(ground_row(&p, "Glucosa", "5,8", None, None), None);
        assert_eq!(ground_row(&p, "Hemoglobina", "92", None, None), None);
    }

    #[test]
    fn a_tall_word_joining_two_rows_never_certifies_the_lower_value() {
        let tall = |text: &str, b: [f64; 4]| Word {
            text: text.into(),
            bbox: b,
            font: String::new(),
            size: 9.0,
            bold: false,
            hidden: None,
        };
        let p = vec![
            tall("Glucosa", [0.0, 0.0, 50.0, 10.0]),
            tall("comment", [100.0, 0.0, 120.0, 30.0]),
            tall("92", [200.0, 15.0, 215.0, 25.0]),
            tall("mg/dL", [220.0, 15.0, 250.0, 25.0]),
        ];
        assert_eq!(ground_row(&p, "Glucosa", "92", Some("mg/dL"), None), None);
        let found = locate_row(&p, "Glucosa", "92", Some("mg/dL"), None).expect("the location stays");
        assert_eq!(found.mismatch, Some("name"));
    }

    #[test]
    fn a_claimed_box_must_hold_the_value() {
        let p = page();
        assert_eq!(
            ground_row(&p, "Leucocitos", "5,8", None, Some([50.0, 164.0, 380.0, 178.0])),
            Some([56.0, 166.0, 315.0, 176.0])
        );
        // a box drawn tight around the value cell alone still grounds: the name is found on its line
        assert_eq!(
            ground_row(&p, "Leucocitos", "5,8", None, Some([298.0, 165.0, 317.0, 177.0])),
            Some([56.0, 166.0, 315.0, 176.0])
        );
        assert_eq!(
            ground_row(&p, "Leucocitos", "5,8", None, Some([50.0, 148.0, 380.0, 162.0])),
            None
        );
    }

    #[test]
    fn a_box_never_stands_in_for_the_name() {
        let p = page();
        let whole_page = Some([0.0, 0.0, 10_000.0, 10_000.0]);
        assert_eq!(ground_row(&p, "Hemoglobina", "92", None, whole_page), None);
        assert_eq!(ground_row(&p, "Glucosa", "5,8", None, whole_page), None);
        assert_eq!(
            ground_row(&p, "Glucosa", "92", Some("mg/dL"), whole_page),
            Some([56.0, 150.0, 360.0, 160.0])
        );
    }

    fn line(text: &[(&str, f64, f64)], y: f64) -> Vec<Word> {
        text.iter().map(|(t, x0, x1)| w(t, *x0, y, *x1)).collect()
    }

    #[test]
    fn a_shared_word_does_not_certify_another_analyte() {
        let p = line(
            &[
                ("HDL", 56.0, 80.0),
                ("cholesterol", 84.0, 140.0),
                ("50", 300.0, 312.0),
                ("mg/dL", 330.0, 360.0),
            ],
            150.0,
        );
        let at = locate_row(&p, "LDL cholesterol", "50", Some("mg/dL"), None).expect("printed 50");
        // the location is kept for a person to compare, but it is not a match
        assert_eq!(at.mismatch, Some("name"));
        assert_eq!(ground_row(&p, "LDL cholesterol", "50", Some("mg/dL"), None), None);
        assert!(ground_row(&p, "HDL cholesterol", "50", Some("mg/dL"), None).is_some());
    }

    #[test]
    fn a_bound_is_not_a_measured_value() {
        let p = line(&[("Glucosa", 56.0, 100.0), ("<0,5H", 300.0, 330.0)], 150.0);
        let at = locate_row(&p, "Glucosa", "0.5", None, None).expect("printed bound");
        assert_eq!(at.mismatch, Some("comparator"));
        assert!(ground_row(&p, "Glucosa", "<0.5", None, None).is_some());
        // a comparator printed apart counts the same
        let apart = line(
            &[("Glucosa", 56.0, 100.0), ("<", 290.0, 296.0), ("0,5", 300.0, 315.0)],
            150.0,
        );
        let at = locate_row(&apart, "Glucosa", "0.5", None, None).expect("separate comparator");
        assert_eq!(at.mismatch, Some("comparator"));
        assert!(ground_row(&apart, "Glucosa", "<0,5", None, None).is_some());
    }

    #[test]
    fn a_unit_printed_beside_the_value_must_be_the_proposed_one() {
        let p = page();
        let at = locate_row(&p, "Glucosa", "92", Some("mmol/L"), None).expect("printed 92");
        assert_eq!(at.mismatch, Some("unit"));
        // a localized decimal with the same unit in another spelling still matches
        let cells = line(
            &[
                ("Leucocitos", 56.0, 110.0),
                ("5,8", 300.0, 315.0),
                ("x10^3/µL", 330.0, 370.0),
            ],
            166.0,
        );
        assert!(ground_row(&cells, "Leucocitos", "5.8", Some("10*3/uL"), None).is_some());
        // a flag beside the value is no unit
        let flagged = line(
            &[("Glucosa", 56.0, 100.0), ("92", 300.0, 312.0), ("H", 316.0, 322.0)],
            150.0,
        );
        assert!(ground_row(&flagged, "Glucosa", "92", Some("mg/dL"), None).is_some());
    }

    fn unit_mismatch(tail: &str, proposed: &str) -> Option<&'static str> {
        let mut words = page();
        words.truncate(2);
        for (i, token) in tail.split_whitespace().enumerate() {
            let x = 330.0 + 50.0 * i as f64;
            words.push(w(token, x, 150.0, x + 40.0));
        }
        locate_row(&words, "Glucosa", "92", Some(proposed), None)
            .expect("printed 92")
            .mismatch
    }

    #[test]
    fn printed_flags_do_not_hide_the_unit() {
        for tail in ["H mmol/L", "L mmol/L", "* mmol/L", "↑ mmol/L", "mmol/L H"] {
            assert_eq!(unit_mismatch(tail, "mg/dL"), Some("unit"), "{tail}");
            assert_eq!(unit_mismatch(tail, "mmol/L"), None, "{tail}");
        }
        assert_eq!(unit_mismatch("H comment mmol/L", "mg/dL"), None);
        let mut p = page();
        p[1].text = "92H".into();
        assert!(ground_row(&p, "Glucosa", "92", Some("mmol/L"), None).is_none());
    }

    #[test]
    fn printed_ranges_do_not_become_units() {
        for tail in [
            "70-100 mg/dL",
            "70 – 100 mg/dL",
            "<100 mg/dL",
            "mg/dL 70-100",
            "H 70-100 mg/dL",
        ] {
            assert_eq!(unit_mismatch(tail, "mg/dL"), None, "{tail}");
            assert_eq!(unit_mismatch(tail, "mmol/L"), Some("unit"), "{tail}");
        }
        assert_eq!(unit_mismatch("70-100", "mg/dL"), None);
        assert_eq!(unit_mismatch("mm3", "mg/dL"), Some("unit"));
    }

    #[test]
    fn printed_single_letter_units_are_checked() {
        for (shown, wrong) in [("g", "kg"), ("U", "mg"), ("h", "s")] {
            assert_eq!(unit_mismatch(shown, wrong), Some("unit"), "{shown}");
            assert_eq!(unit_mismatch(shown, shown), None, "{shown}");
        }
    }

    #[test]
    fn a_bare_l_never_makes_a_unit_match() {
        // a low flag or litre: alone, the page cannot settle the unit
        for proposed in ["L", "mL", "mg/dL"] {
            assert_eq!(unit_mismatch("L", proposed), Some("unit"), "{proposed}");
        }
        // a unit after it makes it a flag, past ranges and flags
        for tail in ["L 70-100 mg/dL", "L H mg/dL", "L 70 – 100 mg / dL"] {
            assert_eq!(unit_mismatch(tail, "L"), Some("unit"), "{tail}");
            assert_eq!(unit_mismatch(tail, "mg/dL"), None, "{tail}");
        }
        // a compound it starts stays a unit, whatever follows
        for tail in ["L / min L", "L/min L", "L / min H", "L / min 70-100"] {
            assert_eq!(unit_mismatch(tail, "L/min"), None, "{tail}");
            assert_eq!(unit_mismatch(tail, "mL/min"), Some("unit"), "{tail}");
        }
    }

    #[test]
    fn comparator_aliases_match_normalizer() {
        let le = line(
            &[
                ("Glucosa", 56.0, 100.0),
                ("=<0,5", 300.0, 330.0),
                ("mg/dL", 340.0, 370.0),
            ],
            150.0,
        );
        assert!(ground_row(&le, "Glucosa", "<=0,5", Some("mg/dL"), None).is_some());
        let at = locate_row(&le, "Glucosa", "<0,5", Some("mg/dL"), None).expect("printed =<0,5");
        assert_eq!(at.mismatch, Some("comparator"));
        assert!(ground_row(&le, "Glucosa", "0,5", Some("mg/dL"), None).is_none());

        let ge = line(
            &[
                ("Glucosa", 56.0, 100.0),
                ("=>10", 300.0, 325.0),
                ("mg/dL", 340.0, 370.0),
            ],
            150.0,
        );
        assert!(ground_row(&ge, "Glucosa", ">=10", Some("mg/dL"), None).is_some());
        let at = locate_row(&ge, "Glucosa", ">10", Some("mg/dL"), None).expect("printed =>10");
        assert_eq!(at.mismatch, Some("comparator"));

        let apart = line(
            &[
                ("Glucosa", 56.0, 100.0),
                ("=<", 285.0, 296.0),
                ("0,5", 300.0, 315.0),
                ("mg/dL", 340.0, 370.0),
            ],
            150.0,
        );
        assert!(ground_row(&apart, "Glucosa", "<=0.5", Some("mg/dL"), None).is_some());
    }

    #[test]
    fn split_printed_units_are_assembled_before_comparison() {
        for (tail, proposed) in [
            ("mg / dL", "mg/dL"),
            ("mg/ dL", "mg/dL"),
            ("mg /dL", "mg/dL"),
            ("mmol / L", "mmol/L"),
            ("H mg / dL 70-100", "mg/dL"),
            ("70-100 mg / dL", "mg/dL"),
            ("L / min", "L/min"),
            ("x10^3 / µL", "10*3/uL"),
            ("4000-10000 /µL", "/µL"),
            ("4000-10000 / µL", "/µL"),
            ("H /µL", "/µL"),
            ("H / µL 4000-10000", "/µL"),
            ("L /µL", "/µL"),
            ("L / µL", "/µL"),
            ("L / µL 4000-10000", "/µL"),
        ] {
            assert_eq!(unit_mismatch(tail, proposed), None, "{tail} vs {proposed}");
        }
        for (tail, wrong) in [
            ("mg / dL", "mg"),
            ("mg / dL", "mmol/L"),
            ("mmol / L", "mg/dL"),
            ("H mg / dL 70-100", "mmol/L"),
            ("L / min", "mL/min"),
            ("4000-10000 /µL", "/mL"),
            ("H /µL", "mg/dL"),
            ("L /µL", "mL"),
            ("L / µL", "mg/dL"),
        ] {
            assert_eq!(unit_mismatch(tail, wrong), Some("unit"), "{tail} vs {wrong}");
        }
    }

    #[test]
    fn a_later_place_that_reads_as_proposed_wins() {
        let twice = line(
            &[
                ("Glucosa", 56.0, 100.0),
                ("<0,5", 300.0, 318.0),
                ("mg/dL", 322.0, 352.0),
                ("0,5", 360.0, 375.0),
                ("mg/dL", 380.0, 410.0),
            ],
            150.0,
        );
        let later = ground_row(&twice, "Glucosa", "0.5", Some("mg/dL"), None).expect("the printed 0,5");
        assert_eq!(later[2], 410.0, "the box ends at the second unit");
        let first = ground_row(&twice, "Glucosa", "<0,5", Some("mg/dL"), None).expect("the printed <0,5");
        assert_eq!(first[2], 352.0, "the box ends at the first unit");
        // no place reads as proposed: the mismatch is kept, with a place to compare
        let other = locate_row(&twice, "Glucosa", "0.5", Some("mmol/L"), None).expect("located");
        assert!(other.mismatch.is_some(), "{other:?}");
    }

    #[test]
    fn another_analyte_on_the_line_neither_grounds_nor_names() {
        let two = line(
            &[
                ("Glucosa", 56.0, 100.0),
                ("<0,5", 300.0, 318.0),
                ("mg/dL", 322.0, 352.0),
                ("Creatinina", 360.0, 410.0),
                ("0,5", 420.0, 435.0),
                ("mg/dL", 440.0, 470.0),
            ],
            150.0,
        );
        // Glucosa's cell prints <0,5: Creatinina's 0,5 never stands in for it
        let at = locate_row(&two, "Glucosa", "0.5", Some("mg/dL"), None).expect("printed <0,5");
        assert_eq!(at.mismatch, Some("comparator"));
        assert_eq!(at.bbox[2], 352.0, "the place stays in Glucosa's cell");
        assert_eq!(ground_row(&two, "Glucosa", "0.5", Some("mg/dL"), None), None);
        assert!(ground_row(&two, "Creatinina", "0.5", Some("mg/dL"), None).is_some());
        // a name word in the previous cell does not complete this cell's name
        let lipids = line(
            &[
                ("LDL", 56.0, 80.0),
                ("120", 200.0, 215.0),
                ("mg/dL", 220.0, 250.0),
                ("HDL", 260.0, 284.0),
                ("cholesterol", 288.0, 340.0),
                ("50", 400.0, 412.0),
                ("mg/dL", 420.0, 450.0),
            ],
            150.0,
        );
        let at = locate_row(&lipids, "LDL cholesterol", "50", Some("mg/dL"), None).expect("printed 50");
        assert_eq!(at.mismatch, Some("name"));
        assert!(ground_row(&lipids, "HDL cholesterol", "50", Some("mg/dL"), None).is_some());
        // name words that carry digits, and a slash unit, stay in one cell
        let a1c = line(
            &[
                ("Hb", 56.0, 70.0),
                ("A1c", 74.0, 90.0),
                ("5,6", 300.0, 315.0),
                ("x10^3", 320.0, 345.0),
                ("/", 348.0, 352.0),
                ("µL", 355.0, 365.0),
            ],
            150.0,
        );
        assert!(ground_row(&a1c, "Hb A1c", "5.6", Some("10*3/uL"), None).is_some());
        let a1c_pct = line(
            &[
                ("Hb", 56.0, 70.0),
                ("A1c", 74.0, 90.0),
                ("5,6", 300.0, 315.0),
                ("%", 320.0, 328.0),
            ],
            150.0,
        );
        assert!(ground_row(&a1c_pct, "Hb A1c", "5.6", Some("%"), None).is_some());
        // standalone numbers inside a multi-word name stay part of the name, never a value
        let vit_d = line(
            &[
                ("Vitamin", 56.0, 100.0),
                ("25", 104.0, 118.0),
                ("OH", 122.0, 140.0),
                ("D", 144.0, 154.0),
                ("32", 300.0, 312.0),
                ("ng/mL", 320.0, 355.0),
            ],
            150.0,
        );
        assert!(
            ground_row(&vit_d, "Vitamin 25 OH D", "32", Some("ng/mL"), None).is_some(),
            "Vitamin 25 OH D 32 ng/mL should ground"
        );
        assert_eq!(
            ground_row(&vit_d, "Vitamin 25 OH D", "25", Some("ng/mL"), None),
            None,
            "25 is part of the analyte name, never the measured value"
        );
        // repeated name on the same line: each occurrence is tried and the matching one wins
        let repeated = line(
            &[
                ("Glucosa", 56.0, 100.0),
                ("<0,5", 110.0, 130.0),
                ("mg/dL", 135.0, 165.0),
                ("Glucosa", 200.0, 244.0),
                ("0,5", 254.0, 270.0),
                ("mg/dL", 275.0, 305.0),
            ],
            150.0,
        );
        let at = ground_row(&repeated, "Glucosa", "0.5", Some("mg/dL"), None).expect("second Glucosa");
        assert_eq!(at[0], 200.0);
        assert_eq!(at[2], 305.0);
    }

    #[test]
    fn hidden_words_never_name_or_ground() {
        let mut p = page();
        p[3].hidden = Some("white".into());
        assert_eq!(ground_row(&p, "Leucocitos", "5,8", None, None), None);
    }

    /// Some US reports print the collection date after the range, with no unit on the line:
    /// `92 70 - 99 03/14/2026 LabNorte`. A date is not a unit: it is skipped like the range, so it
    /// says nothing against the proposed unit, and a unit printed before or after it is still compared.
    #[test]
    fn a_date_after_the_value_is_not_a_unit_the_page_shows() {
        for tail in [
            "70 - 99 03/14/2026 LabNorte",
            "03/14/2026 LabNorte",
            "H 70 - 99 3/14/26",
            "70 - 99 2026/3/14",
        ] {
            assert_eq!(unit_mismatch(tail, "mg/dL"), None, "{tail}");
        }
        for tail in [
            "mg/dL 70 - 99 03/14/2026",
            "70 - 99 mg/dL 03/14/2026",
            "70 - 99 03/14/2026 mg/dL",
            "03/14/2026 mg/dL LabNorte",
        ] {
            assert_eq!(unit_mismatch(tail, "mg/dL"), None, "{tail}");
            assert_eq!(unit_mismatch(tail, "mmol/L"), Some("unit"), "{tail}");
        }
        for (text, date) in [
            ("03/14/2026", true),
            ("14/03/2026", true),
            ("14/3/2026", true),
            ("3/14/26", true),
            ("2026/03/14", true),
            ("26/3/14", true),
            ("03/14", false),
            ("120/80", false),
            ("1/2/3/4", false),
            ("mg/dL", false),
            ("/uL", false),
        ] {
            assert_eq!(classify(text) == Printed::Date, date, "{text}");
        }
    }
}
