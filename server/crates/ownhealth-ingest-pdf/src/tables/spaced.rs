//! Some reports centre the column titles, right-align results, and move whole rows
//! to make room for long test names. Using the title's left edge as a separator
//! puts the unit in the result and the reference interval in the unit.
//! Keep the original tokens and only propose rows with an unambiguous split.

use super::{
    Cell, Cells, MAX_INFERRED_LINE_WORDS, PWord, PageModel, PageResult, Row, boxes, fold, is_metadata, line_text, rx,
};
use ownhealth_normalize::units::{UnitOrigin, read_unit};
use regex::Regex;
use std::sync::LazyLock;

// Below even the lowest configurable auto-accept threshold.
const REVIEW: f64 = 0.8;

static NUMBER: LazyLock<Regex> = LazyLock::new(|| rx(r"^[<>≤≥]?[=]?[+-]?\d+(?:[.,]\d+)?$"));
static INTERVAL: LazyLock<Regex> =
    LazyLock::new(|| rx(r"^\({0,2}(?:[<>≤≥]=?\s*|[+-]?\d+(?:[.,]\d+)?\s*[-–—]\s*)[+-]?\d+(?:[.,]\d+)?\)?$"));
static COUNT_UNIT: LazyLock<Regex> = LazyLock::new(|| rx(r"^\*?(?:1000|10\^\d{1,2})/(?:mm3|L)$"));

fn unit(text: &str) -> bool {
    text.len() <= 32
        && (read_unit(Some(text), UnitOrigin::DisplayUcum).is_some()
            || COUNT_UNIT.is_match(text)
            || matches!(text, "AU/mL" | "mkmol/l" | "sec." | "fl." | "mm/h" | "U/l"))
}

/// Free-text values are valid results. Only discard explicit page numbers.
pub(super) fn is_parameter(r: &Row) -> bool {
    static PAGE: LazyLock<Regex> = LazyLock::new(|| rx(r"^page\s+\d+\s+of\s+\d+$"));
    !PAGE.is_match(&fold(&line_text(&r.words)))
}

pub(super) fn header(line: &[PWord]) -> bool {
    matches!(
        fold(&line_text(line)).as_str(),
        "test name result unit reference range"
            | "test name result units reference range"
            | "test name result unit reference interval"
            | "test name result units reference interval"
    )
}

fn add(cells: &mut Cells, key: &str, words: &[PWord]) {
    if !words.is_empty() {
        cells.set(key, Cell::new(line_text(words), Some(boxes(words)), REVIEW));
    }
}

fn row(page: i32, line: &[PWord], start: usize, end: usize, unit: &[PWord], range: &[PWord]) -> Option<Row> {
    let name = line_text(&line[..start]);
    let name = name.trim_end_matches([' ', '.', ':', '…', '·']);
    if name.chars().filter(|c| c.is_alphabetic()).take(2).count() < 2
        || name.ends_with(['<', '>', '≤', '≥', '='])
        || name.ends_with(" -")
        || name.ends_with(" +")
        || name.len() > 200
    {
        return None;
    }
    let mut cells = Cells::default();
    cells.set("name", Cell::new(name.into(), Some(boxes(&line[..start])), REVIEW));
    add(&mut cells, "value", &line[start..end]);
    add(&mut cells, "unit", unit);
    add(&mut cells, "ref_range", range);
    Some(Row {
        page_no: page,
        kind: "result".into(),
        cells,
        words: line.to_vec(),
        section: None,
        specimen: None,
        notes: vec![],
    })
}

fn headed(page: i32, line: &[PWord], heading: &[PWord]) -> Option<Row> {
    let first = line.first()?;
    let result = heading.iter().find(|w| w.text.eq_ignore_ascii_case("result"))?;
    if (first.x0 - heading[0].x0).abs() > 48.0 || is_metadata(&line_text(line)) {
        return None;
    }
    for start in 1..line.len() {
        let token = &line[start];
        if token.x1 < result.x0 - 32.0 || token.x0 > result.x1 + 80.0 {
            continue;
        }
        let prev = &line[start - 1];
        if token.x0 - prev.x1 < 5.0 && !prev.text.ends_with([':', '.', '…']) {
            continue;
        }
        // A second standalone number in the result column is ambiguous.
        if line[1..start]
            .iter()
            .any(|w| w.x1 >= result.x0 - 32.0 && NUMBER.is_match(&w.text))
        {
            continue;
        }
        let tail = &line[start..];
        // Qualitative classes are printed categories, never bare measurements.
        if let [class, rank] = tail
            && class.text.eq_ignore_ascii_case("class")
            && matches!(rank.text.as_str(), "0" | "1" | "2" | "3" | "4" | "5" | "6")
        {
            return row(page, line, start, line.len(), &[], &[]);
        }
        let split = matches!(token.text.as_str(), "<" | ">" | "<=" | ">=" | "≤" | "≥");
        let end = start + if split { 2 } else { 1 };
        if !line.get(end - 1).is_some_and(|n| NUMBER.is_match(&n.text)) {
            continue;
        }
        let flag = line
            .get(end)
            .is_some_and(|w| matches!(w.text.as_str(), "H" | "L" | "HH" | "LL" | "↑" | "↓"));
        let rest = &line[end + usize::from(flag)..];
        let (units, range) = match rest.split_first() {
            // UCUM accepts numeric factors, but a second number could be another result.
            Some((u, after)) if !NUMBER.is_match(&u.text) && unit(&u.text) => (&rest[..1], after),
            _ => (&[][..], rest),
        };
        if (units.is_empty() && range.is_empty()) || (!range.is_empty() && !INTERVAL.is_match(&line_text(range))) {
            continue;
        }
        let mut r = row(page, line, start, end, units, range)?;
        if flag {
            add(&mut r.cells, "flag", &line[end..end + 1]);
        }
        return Some(r);
    }
    None
}

fn report_end(text: &str) -> bool {
    super::is_stop(text, &super::GENERIC) || text.starts_with("reported by") || text.starts_with("verified by")
}

pub(super) fn extract(page: &PageModel, lines: &[Vec<PWord>]) -> PageResult {
    let mut heading = None;
    let mut rows = Vec::new();
    let mut first_header = None;
    let mut headers = 0;
    for line in lines {
        let text = fold(&line_text(line));
        let text = super::strip(&text);
        if text.starts_with("pagina ") {
            continue;
        }
        if report_end(text) {
            heading = None;
            continue;
        }
        if line.len() > MAX_INFERRED_LINE_WORDS {
            continue;
        }
        if header(line) {
            heading = Some(line.as_slice());
            headers += 1;
            first_header.get_or_insert(line[0].top);
            continue;
        }
        if let Some(h) = heading
            && !text.starts_with("reference")
            && let Some(r) = headed(page.page_no, line, h)
        {
            rows.push(r);
        }
    }
    // A rejected block still needs review, but must not cut off Spanish inference.
    if rows.is_empty() {
        first_header = None;
        headers = 0;
    }
    PageResult {
        headers,
        first_header,
        lines_in_tables: rows.len(),
        rows,
        needs_review: true,
    }
}

// When OCR has lost the headings, require repeated short test codes, numeric
// results and known units in the same columns. An interval on a line of its
// own is evidence of the layout, never evidence of a particular row's bounds.
static CODE: LazyLock<Regex> = LazyLock::new(|| rx(r"^[A-Za-z][A-Za-z0-9.+-]{1,14}(?: (?:%|free|total|-[A-Za-z]))?$"));

fn sparse_row(page: i32, line: &[PWord]) -> Option<Row> {
    let (unit_word, rest) = line.split_last()?;
    if !(2..=7).contains(&rest.len()) || !unit(&unit_word.text) {
        return None;
    }
    let i = rest.iter().position(|w| NUMBER.is_match(&w.text))?;
    if i == 0 || rest[i].x0 - rest[i - 1].x1 < 24.0 || unit_word.x0 - rest[i].x1 < 24.0 {
        return None;
    }
    let mut end = i;
    // A dangling bracket can be all that survived OCR of the long
    // description. Keep the printed test code, never infer missing letters.
    while end > 0 && matches!(line[end - 1].text.as_str(), ")" | "()") {
        end -= 1;
    }
    let code = line_text(&line[..end]);
    if matches!(
        fold(&code).as_str(),
        "age" | "dob" | "id" | "date" | "page" | "dose" | "price" | "total"
    ) || !CODE.is_match(&code)
        || !code.chars().any(|c| c.is_ascii_uppercase())
        || is_metadata(&code)
    {
        return None;
    }
    let tail = &rest[i + 1..];
    let (flag, range) = match tail.split_first() {
        Some((word, after)) if matches!(word.text.as_str(), "H" | "L" | "HH" | "LL" | "↑" | "↓") => {
            (&tail[..1], after)
        }
        _ => (&[][..], tail),
    };
    // Several age or sex-specific intervals can overlap vertically. Do not choose
    // between them or mistake an extra number for another measurement.
    let range = if range.is_empty() || INTERVAL.is_match(&line_text(range)) {
        range
    } else if range[0].x0 - rest[i].x1 >= 24.0
        && range.iter().any(|w| INTERVAL.is_match(w.text.trim_start_matches('.')))
        && !range.iter().any(|w| w.text.contains([':', '@', '/']))
        && range.iter().enumerate().all(|(k, w)| {
            !super::NUMBER_FULL.is_match(&w.text)
                || (k > 0 && INTERVAL.is_match(&line_text(&range[k - 1..=k])))
                || (k + 1 < range.len() && INTERVAL.is_match(&line_text(&range[k..=k + 1])))
        })
    {
        &[]
    } else {
        return None;
    };
    let mut r = row(page, line, i, i + 1, &line[rest.len()..], range)?;
    add(&mut r.cells, "name", &line[..end]);
    add(&mut r.cells, "flag", flag);
    Some(r)
}

pub(crate) fn sparse(page: &PageModel) -> Vec<Row> {
    if !page.flags.contains_key("ocr") {
        return Vec::new();
    }
    let lines = super::group_lines(&page.visible(), 0.5);
    let mut candidates = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let text = fold(&line_text(line));
        let text = super::strip(&text);
        if text.starts_with("pagina ") {
            continue;
        }
        if report_end(text) {
            break;
        }
        let Some(r) = sparse_row(page.page_no, line) else {
            continue;
        };
        let Some(value) = r.cells.get("value").and_then(|c| c.bbox) else {
            continue;
        };
        let last = &line[line.len() - 1];
        let has_range = !r.text("ref_range").is_empty()
            || i.checked_sub(1).and_then(|prev| lines.get(prev)).is_some_and(|l| {
                l.len() <= 3
                    && INTERVAL.is_match(&line_text(l))
                    && l[0].x0 >= value[2]
                    && l[l.len() - 1].x1 <= last.x1
                    && line[0].top - l[0].bottom < 24.
            });
        candidates.push(([line[0].x0, value[0], last.x0], has_range, r));
    }
    // Keep rows with no range only if the page establishes the same three
    // columns on other lines. A price list or prescription is not a lab table.
    let aligned = |a: &[f64; 3], b: &[f64; 3]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 20.);
    // Bound the search on noisy pages. An isolated first row cannot establish a layout.
    let evidence: Vec<_> = candidates
        .iter()
        .filter(|(_, range, _)| *range)
        .map(|(pos, _, _)| *pos)
        .collect();
    let Some(anchor) = evidence.iter().enumerate().find_map(|(i, pos)| {
        evidence[i + 1..]
            .iter()
            .take(if i == 0 { evidence.len() } else { 16 })
            .any(|other| aligned(pos, other))
            .then_some(pos)
    }) else {
        return Vec::new();
    };
    candidates.retain(|(pos, _, _)| aligned(pos, anchor));
    candidates.into_iter().map(|(_, _, row)| row).collect()
}

/// A centred heading can put the first bound or comparator of a range just
/// inside the unit column. Split only a complete unit followed by a complete
/// interval on this same line. Do not move any token into the result cell.
pub(super) fn repair_range(row: &mut Row) {
    let Some(start) = row.cells.get("unit").and_then(|c| c.bbox) else {
        return;
    };
    let Some(value) = row.cells.get("value").and_then(|c| c.bbox) else {
        return;
    };
    if row.words.len() > MAX_INFERRED_LINE_WORDS {
        return;
    }
    let mut tail: Vec<_> = row.words.iter().filter(|w| w.x0 >= start[0] - 0.01).cloned().collect();
    if !(2..=8).contains(&tail.len()) || tail.iter().any(|w| w.top >= value[3] || w.bottom <= value[1]) {
        return;
    }
    tail.sort_by(|a, b| a.x0.total_cmp(&b.x0));
    let range = line_text(&tail[1..]);
    if unit(&tail[0].text) && tail[0].text != row.text("unit") && INTERVAL.is_match(&range) {
        add(&mut row.cells, "unit", &tail[..1]);
        add(&mut row.cells, "ref_range", &tail[1..]);
    }
}
