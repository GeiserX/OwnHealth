//! Lab table extraction from a page's word layer (`ingest/pdf/tables.py`, ingestion.md 7).
//!
//! One engine, two configurations: a vendor template (`templates`, prior 1.0) pins the header words,
//! locale, flag tokens and stop lines of one provider; the generic rules (prior 0.95) use the header
//! vocabulary of es/en/de/fr. Both find a header line with name and value columns, cut the page into
//! column ranges from the header word positions, group words into lines by vertical overlap, and turn
//! each line below the header into a result row, a pending ("ordered but missing") line, a section
//! title, or a continuation of the row above (wrapped names, two-line ranges). Ordinary tables keep unclear
//! lines as low-confidence rows. Centred tables propose only unambiguous rows and flag the page
//! for review so the reader can check the rest against the original.

mod spaced;
pub(crate) use spaced::sparse as sparse_ocr_rows;

use std::collections::BTreeSet;
use std::sync::LazyLock;

use ownhealth_core::acceptance::MIN_THRESHOLD;
use ownhealth_normalize::text::{ends_in_written_limit, written_comparator};
use regex::Regex;
use serde_json::{Value, json};

use crate::classify::{SPANISH_LOCALE, fold, label_values, reads_as_date};
use crate::py::{az, has_bounded, py_isupper, py_round, py_round3, strip, strip_chars};
use crate::textlayer::{PWord, PageModel, group_lines, union};

pub const REQUIRED: [&str; 3] = ["name", "value", "unit"];

pub const GENERIC_HEADERS: [(&str, &[&str]); 6] = [
    (
        "name",
        &[
            "prueba",
            "pruebas",
            "analisis",
            "determinacion",
            "parametro",
            "magnitud",
            "magnitudes",
            "nombre",
            "determinaciones",
            "serologia",
            "test",
            "tests",
            "analyte",
            "investigation",
            "parameter",
            "examination",
            "untersuchung",
            "analyt",
            "kenngrosse",
            "analyse",
            "analyses",
            "examen",
            "parametre",
        ],
    ),
    (
        "value",
        &[
            "valor hallado",
            "valor obtenido",
            "valor actual",
            "resultado",
            "resultados",
            "result",
            "results",
            "value",
            "ergebnis",
            "wert",
            "messwert",
            "resultat",
            "valeur",
        ],
    ),
    (
        "unit",
        &[
            "unidades",
            "unidad",
            "uds",
            "units",
            "unit",
            "einheit",
            "einheiten",
            "unite",
            "unites",
        ],
    ),
    (
        "ref_range",
        &[
            "valores de referencia",
            "valor de referencia",
            "valores de normalidad",
            "valores normales",
            "rangos",
            "intervalo de referencia",
            "rango de referencia",
            "v. referencia",
            "val. referencia",
            "v.referencia",
            "v.de referencia",
            "referencia",
            "reference range",
            "reference interval",
            "ref. range",
            "reference",
            "range",
            "referenzbereich",
            "normbereich",
            "referenzwerte",
            "referenz",
            "valeurs de reference",
            "valeurs usuelles",
            "intervalle de reference",
            "valeurs normales",
            "normes",
        ],
    ),
    (
        "annotation",
        &[
            "validacion",
            "firma",
            "estado",
            "valor s.i.",
            "valor anterior",
            "valor previo",
        ],
    ),
    (
        "flag",
        &[
            "indicador",
            "A",
            "marca",
            "flag",
            "flags",
            "kennz.",
            "kennzeichen",
            "bewertung",
            "indicateur",
            "alerte",
        ],
    ),
];

pub const FLAG_TOKENS: [&str; 21] = [
    "H", "L", "HH", "LL", "A", "*", "**", "+", "-", "++", "--", "↑", "↓", "(H)", "(L)", "▲", "▼", "h", "l", "(+)",
    "(-)",
];

const TEXT_RESULTS: [&str; 28] = [
    "negativo",
    "negativa",
    "positivo",
    "positiva",
    "no detectado",
    "no detectable",
    "indetectable",
    "trazas",
    "ausencia",
    "presencia",
    "normal",
    "negative",
    "positive",
    "not detected",
    "undetectable",
    "trace",
    "absent",
    "present",
    "negativ",
    "positiv",
    "nicht nachweisbar",
    "spuren",
    "negatif",
    "positif",
    "non detecte",
    "traces",
    "absence",
    "presence",
];
const PENDING: [&str; 12] = [
    "pendiente",
    "en curso",
    "en proceso",
    "pending",
    "to follow",
    "in progress",
    "folgt",
    "ausstehend",
    "in arbeit",
    "en cours",
    "a suivre",
    "resultat a suivre",
];
pub const SKIP_PREFIXES: [&str; 13] = [
    "comentario",
    "metodo:",
    "interpretacion:",
    "nota:",
    "observaciones",
    "comment",
    "note:",
    "remark",
    "hinweis",
    "bemerkung",
    "kommentar",
    "remarque",
    "commentaire",
];
pub const STOP_PREFIXES: [&str; 15] = [
    "documento sintetico",
    "validado por",
    "fin del informe",
    "duplicado",
    "fecha de firma:",
    "pagina ",
    "synthetic document",
    "validated by",
    "end of report",
    "synthetisches dokument",
    "validiert",
    "ende des befundes",
    "document synthetique",
    "valide par",
    "fin du compte rendu",
];
const SPECIMENS: [(&str, &[&str]); 4] = [
    ("urine", &["orina", "urine", "urin", "urines", "harn"]),
    (
        "blood",
        &[
            "sangre",
            "blood",
            "blut",
            "sang",
            "hemograma",
            "haematology",
            "hematology",
            "blutbild",
            "hematologie",
        ],
    ),
    (
        "serum",
        &[
            "suero",
            "serum",
            "bioquimica",
            "biochemistry",
            "chemistry",
            "klinische chemie",
            "biochimie",
        ],
    ),
    ("stool", &["heces", "stool", "faeces", "stuhl", "selles"]),
];

fn rx(p: &str) -> Regex {
    Regex::new(p).unwrap_or_else(|e| panic!("bad built-in pattern {p}: {e}"))
}

static VALUE_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^[<>≤≥=]{0,2}\s*[-+]?\d"));
static NUMBER_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"[-+]?\d+(?:[.,']\d+)*"));
static NUMBER_FULL: LazyLock<Regex> = LazyLock::new(|| rx(r"^(?:[-+]?\d+(?:[.,']\d+)*)$"));
static GLUED_FLAG: LazyLock<Regex> = LazyLock::new(|| rx(r"^([<>≤≥=]{0,2}[-+]?\d[\d.,]*)(\*{1,2}|H|L)$"));
static THREE_DIGITS: LazyLock<Regex> = LazyLock::new(|| rx(r"^\d{3}$"));

const COL_MARGIN: f64 = 6.0;
const STRADDLE_PT: f64 = 2.0;
/// A flag token this far right of the range text sits in its own (unheaded) column.
const FLAG_GAP: f64 = 12.0;
/// A gap under this share of the line height joins a line to its neighbour.
const TIGHT: f64 = 0.45;
/// Confidence is rounded to three places before routing.
const INFERRED_MAX_CONF: f64 = MIN_THRESHOLD - 0.001;

#[derive(Debug, Clone, PartialEq)]
pub struct TableSpec {
    /// "template:es/labnorte" or "rules:generic-table"
    pub extractor: String,
    pub version: String,
    pub prior: f64,
    /// column kind -> folded header phrases, in the order given
    pub headers: Vec<(String, Vec<String>)>,
    pub flag_tokens: BTreeSet<String>,
    pub stop: Vec<String>,
    pub skip: Vec<String>,
    pub locale: Option<String>,
}

impl TableSpec {
    pub fn header(&self, kind: &str) -> &[String] {
        self.headers
            .iter()
            .find(|(k, _)| k == kind)
            .map(|(_, v)| v.as_slice())
            .unwrap_or(&[])
    }

    fn is_generic(&self) -> bool {
        self.extractor == GENERIC.extractor
    }

    fn is_flag(&self, t: &str) -> bool {
        self.flag_tokens.contains(t)
    }
}

pub fn strings(xs: &[&str]) -> Vec<String> {
    xs.iter().map(|s| s.to_string()).collect()
}

pub static GENERIC: LazyLock<TableSpec> = LazyLock::new(|| TableSpec {
    extractor: "rules:generic-table".into(),
    version: "1".into(),
    prior: 0.95,
    headers: GENERIC_HEADERS
        .iter()
        .map(|(k, v)| (k.to_string(), strings(v)))
        .collect(),
    flag_tokens: FLAG_TOKENS.iter().map(|s| s.to_string()).collect(),
    stop: strings(&STOP_PREFIXES),
    skip: strings(&SKIP_PREFIXES),
    locale: None,
});

#[derive(Debug, Clone, PartialEq)]
pub struct Cell {
    pub text: String,
    pub bbox: Option<[f64; 4]>,
    pub conf: f64,
    pub bold: bool,
}

impl Cell {
    fn new(text: String, bbox: Option<[f64; 4]>, conf: f64) -> Cell {
        Cell {
            text,
            bbox,
            conf,
            bold: false,
        }
    }

    pub fn as_dict(&self) -> Value {
        let mut d = json!({"text": self.text, "bbox": self.bbox, "conf": py_round3(self.conf)});
        if self.bold {
            d["bold"] = json!(true);
        }
        d
    }
}

/// The cells of a row, in Python's dict insertion order.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Cells(pub Vec<(String, Cell)>);

impl Cells {
    pub fn get(&self, kind: &str) -> Option<&Cell> {
        self.0.iter().find(|(k, _)| k == kind).map(|(_, c)| c)
    }

    pub fn set(&mut self, kind: &str, cell: Cell) {
        match self.0.iter_mut().find(|(k, _)| k == kind) {
            Some((_, c)) => *c = cell,
            None => self.0.push((kind.to_string(), cell)),
        }
    }

    pub fn as_dict(&self) -> Value {
        Value::Object(self.0.iter().map(|(k, c)| (k.clone(), c.as_dict())).collect())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub page_no: i32,
    /// result | pending
    pub kind: String,
    pub cells: Cells,
    pub words: Vec<PWord>,
    pub section: Option<String>,
    pub specimen: Option<String>,
    pub notes: Vec<String>,
}

impl Row {
    pub fn bbox(&self) -> [f64; 4] {
        let boxes: Vec<[f64; 4]> = self.words.iter().map(PWord::bbox).collect();
        union(&boxes)
    }

    pub fn text(&self, kind: &str) -> &str {
        self.cells.get(kind).map(|c| c.text.as_str()).unwrap_or("")
    }

    pub fn conf(&self, prior: f64) -> f64 {
        let m = REQUIRED
            .iter()
            .map(|k| self.cells.get(k).map_or(1.0, |c| c.conf))
            .fold(f64::INFINITY, f64::min);
        py_round3(m * prior)
    }
}

/// Column kind -> x0 for one table region, in insertion order.
pub type Region = Vec<(String, f64)>;

#[derive(Debug, Clone, PartialEq)]
pub struct Header {
    pub top: f64,
    pub bottom: f64,
    pub regions: Vec<Region>,
    implicit_columns: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PageResult {
    pub rows: Vec<Row>,
    pub headers: usize,
    pub lines_in_tables: usize,
    pub first_header: Option<f64>,
    pub(crate) needs_review: bool,
}

fn region_get(r: &Region, kind: &str) -> Option<f64> {
    r.iter().find(|(k, _)| k == kind).map(|(_, x)| *x)
}

fn boxes(words: &[PWord]) -> [f64; 4] {
    let b: Vec<[f64; 4]> = words.iter().map(PWord::bbox).collect();
    union(&b)
}

// --------------------------------------------------------------- headers ----

/// (start, end) word index spans where a header phrase appears, longest phrases first, no overlap.
fn phrase_hits(words: &[PWord], phrases: &[String]) -> Vec<(usize, usize)> {
    let folded: Vec<String> = words
        .iter()
        .map(|w| strip_chars(&fold(&w.text), ":").to_string())
        .collect();
    let mut sorted: Vec<&String> = phrases.iter().collect();
    sorted.sort_by_key(|p| std::cmp::Reverse(p.split_whitespace().count()));
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for phrase in sorted {
        let toks: Vec<&str> = phrase.split_whitespace().collect();
        let n = toks.len();
        if n == 0 || n > folded.len() {
            continue;
        }
        for i in 0..=(folded.len() - n) {
            let matches = if phrase == "A" {
                words[i].text == "A"
            } else {
                folded[i..i + n].iter().map(String::as_str).eq(toks.iter().copied())
            };
            if matches && !spans.iter().any(|(a, b)| i < *b && *a < i + n) {
                spans.push((i, i + n));
            }
        }
    }
    spans.sort();
    spans
}

fn is_stop(text: &str, spec: &TableSpec) -> bool {
    spec.stop.iter().any(|s| text.starts_with(s.as_str()))
}

/// A result separated from its test name and before the next known column.
fn separated_result(row: &[PWord], right_edge: f64) -> Option<f64> {
    row.windows(2).enumerate().find_map(|(i, pair)| {
        let (before, after) = (&pair[0], &pair[1]);
        let cell = &row[i + 1..row.partition_point(|w| w.x0 < right_edge).max(i + 1)];
        (after.x0 - before.x1 >= 24.0 && is_value(&text_of(cell))).then_some(after.x0)
    })
}

fn results_title(line: &[PWord]) -> bool {
    line.len() == 2 && matches!(fold(&line_text(line)).as_str(), "examination results" | "test results")
}

fn has_birth_label(body: &[Vec<PWord>]) -> bool {
    body.iter()
        .take(12)
        .any(|row| label_values(&line_text(row)).iter().any(|(k, _)| *k == "birth"))
}

fn demographic(line: &[PWord]) -> bool {
    let Some(first) = line.first() else { return false };
    let label = fold(&first.text);
    match label.trim_end_matches(':') {
        "age" | "id" => true,
        // Keep multi-word test names such as "Sex hormone binding globulin".
        "sex" | "gender" => label.ends_with(':') || line.len() == 2 || line.get(1).is_some_and(|w| w.text == ":"),
        _ => false,
    }
}

pub fn find_headers(lines: &[Vec<PWord>], spec: &TableSpec) -> Vec<(usize, Header)> {
    let mut found = Vec::new();
    for (li, line) in lines.iter().enumerate() {
        let mut hits: Vec<(f64, &str)> = Vec::new();
        let mut used: BTreeSet<usize> = BTreeSet::new();
        for kind in ["ref_range", "name", "value", "unit", "flag", "annotation"] {
            // multiword kinds first
            for (a, b) in phrase_hits(line, spec.header(kind)) {
                if (a..b).any(|i| used.contains(&i)) {
                    continue;
                }
                used.extend(a..b);
                hits.push((line[a].x0, kind));
            }
        }
        // Every word of a header line is a header word (a result row never is).
        if used.len() < line.len() {
            continue;
        }
        let validation_only = matches!(line.as_slice(), [w] if fold(&w.text) == "validacion")
            && lines[..li]
                .iter()
                .take(8)
                .any(|head| fold(&text_of(head)).contains("informe de resultados de pruebas de laboratorio"));
        if validation_only
            && lines
                .get(li + 1)
                .is_some_and(|row| phrase_hits(row, spec.header("unit")).is_empty())
            && let Some((name_x, value_x)) = lines.iter().skip(li + 1).take(5).find_map(|row| {
                let x = separated_result(row, line[0].x0)?;
                let cell: Vec<_> = row.iter().filter(|w| w.x0 >= x && w.x0 < line[0].x0).cloned().collect();
                (!VALUE_RE.is_match(&fold(&text_of(&cell)))).then(|| (row[0].x0, x))
            })
        {
            hits.extend([(name_x, "name"), (value_x, "value")]);
        }
        let kinds: Vec<&str> = hits.iter().map(|(_, k)| *k).collect();
        let implicit_columns = validation_only || !kinds.contains(&"name") || !kinds.contains(&"value");
        if !kinds.contains(&"value") {
            if !kinds.contains(&"name") || !kinds.contains(&"unit") || !kinds.contains(&"ref_range") {
                continue;
            }
            let name_x = line[0].x0;
            let unit_x = hits.iter().find(|(_, k)| *k == "unit").map_or(0.0, |(x, _)| *x);
            let Some(value_x) = lines
                .iter()
                .skip(li + 1)
                .take(9)
                .filter(|row| (row[0].x0 - name_x).abs() <= 30.0)
                .filter_map(|row| separated_result(row, unit_x - COL_MARGIN))
                .min_by(f64::total_cmp)
            else {
                continue;
            };
            for preceding in lines[..li].iter().rev().take(2) {
                if let [label] = preceding.as_slice()
                    && label.x0 > unit_x
                    && fold(&label.text) == "validacion"
                {
                    hits.push((label.x0, "annotation"));
                    break;
                }
            }
            hits.push((value_x, "value"));
        }
        if !kinds.contains(&"name") {
            // Some tables leave the analyte column unlabelled. Require a reference heading
            // and a result row that actually uses the space to the left of the result heading.
            let value_x = hits.iter().find(|(_, k)| *k == "value").map_or(0.0, |(x, _)| *x);
            let value_end = hits
                .iter()
                .filter_map(|&(x, _)| (x > value_x).then_some(x))
                .min_by(f64::total_cmp)
                .unwrap_or(f64::INFINITY);
            let Some(name_x) = lines
                .iter()
                .skip(li + 1)
                .take(12)
                .find_map(|row| {
                    let (left, right) = row.split_at(row.partition_point(|w| w.x0 < value_x - COL_MARGIN));
                    let first = right.first()?;
                    let last = left.last()?;
                    (first.x0 < value_end && first.x0 - last.x1 >= COL_MARGIN && is_value(&text_of(right)))
                        .then(|| left[0].x0)
                })
                .filter(|_| kinds.contains(&"ref_range"))
            else {
                continue;
            };
            hits.push((name_x, "name"));
        }
        hits.sort_by(|a, b| {
            a.0.total_cmp(&b.0)
                .then((b.1 == "name").cmp(&(a.1 == "name")))
                .then(a.1.cmp(b.1))
        });
        let mut regions: Vec<Region> = Vec::new();
        for (x, kind) in hits {
            let new = kind == "name" || regions.last().is_none_or(|r| region_get(r, kind).is_some());
            if new {
                regions.push(Vec::new());
            }
            if let Some(r) = regions.last_mut() {
                match r.iter_mut().find(|(k, _)| k == kind) {
                    Some((_, v)) => *v = x,
                    None => r.push((kind.to_string(), x)),
                }
            }
        }
        regions.retain(|r| region_get(r, "name").is_some() && region_get(r, "value").is_some());
        if !regions.is_empty() {
            let top = line.iter().map(|w| w.top).fold(f64::INFINITY, f64::min);
            let bottom = line.iter().map(|w| w.bottom).fold(f64::NEG_INFINITY, f64::max);
            found.push((
                li,
                Header {
                    top,
                    bottom,
                    regions,
                    implicit_columns,
                },
            ));
        }
    }
    // A report title over patient details is not a header. A birth label alone
    // does not decide this: a real two-column table can start below that label.
    if spec.is_generic() {
        let mut end = lines.len();
        found.reverse();
        found.retain(|(li, _)| {
            let body = &lines[*li + 1..end];
            end = *li;
            let line = &lines[*li];
            !results_title(line)
                || !has_birth_label(body)
                || body.iter().take_while(|row| !spaced::header(row)).any(|row| {
                    let split = row.partition_point(|w| w.x0 < line[1].x0 - COL_MARGIN);
                    split > 0 && split < row.len() && !demographic(row) && !is_metadata(&line_text(row))
                })
        });
        found.reverse();
    }
    found
}

// --------------------------------------------------------------- columns ----

/// Words per column kind, kinds in the order a word first landed there.
type Parts = Vec<(String, Vec<PWord>)>;

fn part<'a>(parts: &'a Parts, kind: &str) -> &'a [PWord] {
    parts
        .iter()
        .find(|(k, _)| k == kind)
        .map(|(_, v)| v.as_slice())
        .unwrap_or(&[])
}

fn has_part(parts: &Parts, kind: &str) -> bool {
    parts.iter().any(|(k, _)| k == kind)
}

fn sorted_cols(cols: &Region) -> Region {
    let mut order = cols.clone();
    order.sort_by(|a, b| a.1.total_cmp(&b.1));
    order
}

fn assign(words: &[PWord], cols: &Region) -> Parts {
    let order = sorted_cols(cols);
    let mut out: Parts = Vec::new();
    for w in words {
        let mut kind = order[0].0.as_str();
        for (k, x) in &order {
            if w.x0 >= x - COL_MARGIN {
                kind = k;
            }
        }
        match out.iter_mut().find(|(k, _)| k == kind) {
            Some((_, v)) => v.push(w.clone()),
            None => out.push((kind.to_string(), vec![w.clone()])),
        }
    }
    out
}

/// A long parenthetical test name can touch the result or start inside its column.
fn assign_qualitative_boundary(words: &[PWord], cols: &Region, parts: &mut Parts) {
    let Some(value_x) = region_get(cols, "value") else {
        return;
    };
    if is_value(&text_of(part(parts, "value"))) {
        return;
    }
    let next = cols
        .iter()
        .filter_map(|(_, x)| (*x > value_x).then_some(*x - COL_MARGIN))
        .min_by(f64::total_cmp)
        .unwrap_or(f64::INFINITY);
    let end = words.partition_point(|w| w.x0 < next);
    for (i, word) in words[..end].iter().enumerate().skip(1) {
        if word.x1 < value_x - COL_MARGIN || word.x0 > value_x + 36.0 {
            continue;
        }
        let Some((label, suffix)) = word.text.rsplit_once(')') else {
            continue;
        };
        let mut name = words[..i].to_vec();
        let mut last = word.clone();
        last.text = format!("{label})");
        name.push(last);
        let mut value = words[i + 1..end].to_vec();
        if !suffix.is_empty() {
            let mut first = word.clone();
            first.text = suffix.into();
            value.insert(0, first);
        }
        if use_qualitative_boundary(parts, &name, &value) {
            return;
        }
        // If the two paint runs overlap, x-sorting can put the first result glyph
        // before the closing parenthesis. Recover it only when both cells match.
        if let Some((at, initial)) = label.char_indices().next_back()
            && initial.is_alphabetic()
            && let Some(first) = value.first_mut().filter(|first| first.x0 <= word.x1 + COL_MARGIN)
            && let Some(last) = name.last_mut()
        {
            last.text = format!("{})", &label[..at]);
            first.text.insert(0, initial);
            if use_qualitative_boundary(parts, &name, &value) {
                return;
            }
        }
    }
}

fn use_qualitative_boundary(parts: &mut Parts, name: &[PWord], value: &[PWord]) -> bool {
    let result = fold(&text_of(value));
    let known_result =
        ownhealth_normalize::text::text_code(&result).is_some() || (is_value(&result) && !VALUE_RE.is_match(&result));
    if !known_result || !known_analyte_name(name) {
        return false;
    }
    parts.retain(|(kind, _)| kind != "name" && kind != "value");
    parts.extend([("name".into(), name.to_vec()), ("value".into(), value.to_vec())]);
    true
}

fn known_analyte_name(words: &[PWord]) -> bool {
    let key = ownhealth_normalize::tables::fold(&line_text(words));
    ownhealth_normalize::tables::aliases().contains_key(&key)
}

/// A qualitative row can use its own alignment inside an inferred numeric table.
fn qualitative_range_parts(words: &[PWord], spec: &TableSpec) -> Option<Parts> {
    for (i, word) in words.iter().enumerate().skip(1) {
        if word.x0 - words[i - 1].x1 < 12.0 || !word.text.starts_with(char::is_alphabetic) {
            continue;
        }
        let Some(j) = ((i + 1)..words.len()).find(|&j| words[j].x0 - words[j - 1].x1 >= 12.0) else {
            continue;
        };
        let (name, value, range) = (&words[..i], &words[i..j], &words[j..]);
        if ownhealth_normalize::text::text_code(&fold(&text_of(value))).is_none() || !known_analyte_name(name) {
            continue;
        }
        let range_text = text_of(range);
        if RANGE_START.is_match(&fold(&range_text))
            && ownhealth_normalize::parse_range(&range_text, spec.locale.as_deref().unwrap_or(SPANISH_LOCALE), None)
                .is_ok_and(|ranges| matches!(ranges.as_slice(), [r] if r.low.is_some() && r.high.is_some()))
        {
            return Some(vec![
                ("name".into(), name.to_vec()),
                ("value".into(), value.to_vec()),
                ("ref_range".into(), range.to_vec()),
            ]);
        }
    }
    None
}

fn straddles(words: &[PWord], kind: &str, cols: &Region) -> bool {
    let Some(me) = region_get(cols, kind) else { return false };
    let next = cols
        .iter()
        .map(|(_, x)| *x)
        .filter(|x| *x > me)
        .fold(f64::INFINITY, f64::min);
    next.is_finite() && words.iter().any(|w| w.x1 > next - COL_MARGIN + STRADDLE_PT)
}

fn line_text(words: &[PWord]) -> String {
    words
        .iter()
        .map(|word| word.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn text_of(words: &[PWord]) -> String {
    let mut ws: Vec<&PWord> = words.iter().collect();
    ws.sort_by(|a, b| {
        py_round(a.top, 0)
            .total_cmp(&py_round(b.top, 0))
            .then(a.x0.total_cmp(&b.x0))
    });
    ws.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ")
}

pub fn is_value(text: &str) -> bool {
    let f = fold(text);
    let f = strip(&f);
    VALUE_RE.is_match(f)
        || ownhealth_normalize::parse_titre(f).is_some()
        || TEXT_RESULTS.iter().any(|t| {
            f.strip_prefix(t)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '(', ':', '.']))
        })
}

pub fn is_pending(text: &str) -> bool {
    let f = fold(text);
    let f = strip_chars(&f, " .()");
    PENDING.iter().any(|p| f == *p || f.starts_with(p))
}

const COMPARATORS: [&str; 8] = ["<", ">", "≤", "≥", "<=", ">=", "=<", "=>"];

fn is_split_titre(words: &[PWord], head: usize) -> bool {
    let Some([separator, denominator]) = words.get(head..head + 2) else {
        return false;
    };
    if !matches!(separator.text.as_str(), ":" | "/" | "∶") {
        return false;
    }
    let unflagged = GLUED_FLAG.captures(&denominator.text);
    let token = unflagged
        .as_ref()
        .and_then(|m| m.get(1))
        .map_or(denominator.text.as_str(), |m| m.as_str());
    let titre = format!("{} {token}", text_of(&words[..head + 1]));
    ownhealth_normalize::parse_titre(&titre).is_some()
}

/// Split a value cell into (value words, unit words, flag words, spilled name words).
#[allow(clippy::type_complexity)]
fn split_value(words: &[PWord], spec: &TableSpec) -> (Vec<PWord>, Vec<PWord>, Vec<PWord>, Vec<PWord>) {
    let mut ws: Vec<PWord> = words.to_vec();
    ws.sort_by(|a, b| a.x0.total_cmp(&b.x0));
    let mut flags: Vec<PWord> = Vec::new();
    while ws.len() > 1 && spec.is_flag(&ws[0].text) {
        flags.push(ws.remove(0));
    }
    while ws.len() > 1 && ws.last().is_some_and(|w| spec.is_flag(&w.text)) {
        if let Some(w) = ws.pop() {
            flags.insert(0, w);
        }
    }
    // a word before the number that is not part of a value spilled over from the name column
    let mut lead: Vec<PWord> = Vec::new();
    // Find the value after a spilled name, without mistaking a detached comparator or
    // the first word of a multi-word result ("No detectado") for part of the name.
    if !is_value(&text_of(&ws))
        && let Some(start) = (1..ws.len()).find(|&i| is_value(&text_of(&ws[i..])))
    {
        lead.extend(ws.drain(..start));
    }
    let mut units: Vec<PWord> = Vec::new();
    if VALUE_RE.is_match(&fold(&text_of(&ws))) {
        // comparator split from its number: "<" "0,5"
        let mut head = 1;
        if COMPARATORS.contains(&ws[0].text.as_str()) && ws.len() > 1 {
            head = 2;
        }
        // A titre may have its slash or colon in a separate PDF word.
        if is_split_titre(&ws, head) {
            head += 2;
        }
        // a flag glued to the number: "6,2*" or "6,2H"
        let w = ws[head - 1].clone();
        if let Some(m) = GLUED_FLAG.captures(&w.text) {
            let mut num = w.clone();
            num.text = m[1].to_string();
            let mut flag = w.clone();
            flag.text = m[2].to_string();
            flag.x0 = w.x1;
            ws[head - 1] = num;
            flags.push(flag);
        }
        // digit groups split by a space: "250 000" (kept together, and ambiguous enough for review)
        while head < ws.len() && THREE_DIGITS.is_match(&ws[head].text) {
            head += 1;
        }
        let rest = &ws[head..];
        if !rest.is_empty() && !rest.iter().all(|w| NUMBER_FULL.is_match(&w.text)) {
            units = rest.to_vec();
            ws.truncate(head);
        }
    }
    (ws, units, flags, lead)
}

/// Words that deny the limit after them. The cell then keeps its text and gives no number.
const NEGATIONS: [&str; 5] = ["no ", "not ", "nicht ", "pas ", "non "];
/// Words after a number that make it a limit.
const LIMIT_TAILS: [&str; 8] = [
    "o menos",
    "o mas",
    "or less",
    "or more",
    "oder weniger",
    "oder mehr",
    "ou moins",
    "ou plus",
];

/// The words as they are compared with a limit: folded, ß as ss, without the punctuation around them.
fn limit_text(words: &[PWord]) -> String {
    let folded = fold(&text_of(words)).replace('ß', "ss");
    folded.trim_matches(|c: char| !c.is_alphanumeric()).to_string()
}

/// Whether a text from [`limit_text`] is a limit that comes before its number, or the denial of one,
/// and nothing else.
fn is_comparator(text: &str) -> bool {
    let limit = NEGATIONS
        .iter()
        .find_map(|word| text.strip_prefix(word))
        .unwrap_or(text);
    written_comparator(limit).is_some_and(|(_, rest)| rest.trim().is_empty())
}

/// Whether `lead`, the words before the number in a result cell, are a limit written in words
/// ("Inferior a"), so they stay with the number. Words that run on from the name end the name.
fn is_written_limit(lead: &[PWord], name: &[PWord], number: &[PWord]) -> bool {
    is_comparator(&limit_text(lead))
        && VALUE_RE.is_match(&fold(&text_of(number)))
        && name.last().is_none_or(|last| lead[0].x0 - last.x1 >= COL_MARGIN)
}

/// Whether a cell beside the result holds the words of its limit: "Inferior a" or "o menos". A remark
/// such as "Superior a lo normal" does not.
fn holds_limit_words(words: &[PWord]) -> bool {
    let text = limit_text(words);
    ends_in_written_limit(&text)
        || LIMIT_TAILS.iter().any(|tail| {
            text.strip_prefix(tail)
                .is_some_and(|rest| !rest.starts_with(char::is_alphabetic))
        })
}

/// The same for a unit, which can also stand before the words: "mg/dL o menos".
fn unit_holds_limit_words(words: &[PWord]) -> bool {
    let text = limit_text(words);
    holds_limit_words(words)
        || LIMIT_TAILS.iter().any(|tail| {
            text.strip_suffix(tail)
                .is_some_and(|before| !before.ends_with(char::is_alphabetic))
        })
}

/// Whether a line prints the words of a limit without a result. They belong to the result above or
/// below it. In the reference column they belong to the range.
fn is_limit_line(parts: &Parts) -> bool {
    let is_limit = |words: &[PWord]| {
        let text = limit_text(words);
        LIMIT_TAILS.contains(&text.as_str()) || (text.contains(' ') && is_comparator(&text))
    };
    let printed: Vec<PWord> = parts
        .iter()
        .filter(|(kind, _)| kind != "ref_range")
        .flat_map(|(_, words)| words.iter().cloned())
        .collect();
    !VALUE_RE.is_match(&fold(&text_of(part(parts, "value"))))
        && (is_limit(&printed)
            || (!has_part(parts, "name")
                && ["value", "flag", "annotation", "unit"]
                    .iter()
                    .any(|kind| is_limit(part(parts, kind)))))
}

fn section_like(words: &[PWord]) -> bool {
    let letters: String = words
        .iter()
        .flat_map(|w| w.text.chars())
        .filter(|c| c.is_alphabetic())
        .collect();
    (letters.chars().count() >= 4 && py_isupper(&letters)) || words.iter().all(|w| w.bold)
}

fn specimen_of(section: Option<&str>) -> Option<String> {
    let f = fold(section.filter(|s| !s.is_empty())?);
    SPECIMENS
        .iter()
        .find(|(_, words)| words.iter().any(|w| has_bounded(&f, w, az)))
        .map(|(s, _)| s.to_string())
}

fn min_top(ws: &[PWord]) -> f64 {
    ws.iter().map(|w| w.top).fold(f64::INFINITY, f64::min)
}

fn max_bottom(ws: &[PWord]) -> f64 {
    ws.iter().map(|w| w.bottom).fold(f64::NEG_INFINITY, f64::max)
}

// ------------------------------------------------------------------ rows ----

pub fn extract_page(page: &PageModel, spec: &TableSpec) -> PageResult {
    let lines = group_lines(&page.table_words(), 0.5);
    let headers = find_headers(&lines, spec);
    // Parse centred tables only up to the next ordinary header. Keep the original
    // inference boundary when the centred parser could not recover a row.
    let centred = |block: &[Vec<PWord>]| {
        if !spec.is_generic() {
            return None;
        }
        let start = block.iter().position(|line| spaced::header(line))?;
        Some((start, spaced::extract(page, &block[start..])))
    };
    let mut rows = Vec::new();
    let mut in_tables = 0;
    let mut needs_review = false;
    let generic_ocr = page.flags.contains_key("ocr") && spec.is_generic();
    let mut first_header = headers.first().map(|(_, h)| h.top);
    let mut header_count = headers.len();
    if let Some((_, table)) = centred(&lines[..headers.first().map_or(lines.len(), |(li, _)| *li)]) {
        first_header = table.first_header.or(first_header);
        header_count += table.headers;
        in_tables += table.lines_in_tables;
        needs_review = true;
        rows.extend(table.rows);
    }
    for (hi, (li, header)) in headers.iter().enumerate() {
        let end = headers.get(hi + 1).map_or(lines.len(), |(l, _)| *l);
        let body = &lines[li + 1..end];
        let following = centred(body);
        let body = &body[..following.as_ref().map_or(body.len(), |(start, _)| *start)];
        // "Test Results" can introduce patient details before the actual results.
        // Keep the header and exclude demographic lines, even if they span both columns.
        let patient_block = spec.is_generic() && results_title(&lines[*li]) && has_birth_label(body);
        let parameters = generic_ocr && fold(&line_text(&lines[*li])).starts_with("parameter result ");
        let starts: Vec<f64> = header
            .regions
            .iter()
            .map(|r| r.iter().map(|(_, x)| *x).fold(f64::INFINITY, f64::min))
            .collect();
        for (ri, cols) in header.regions.iter().enumerate() {
            let x_lo = if ri > 0 { starts[ri] - COL_MARGIN } else { -1e9 };
            let x_hi = starts.get(ri + 1).map_or(1e9, |s| s - COL_MARGIN);
            let segs: Vec<Vec<PWord>> = body
                .iter()
                .filter(|line| !patient_block || !demographic(line))
                .map(|line| {
                    line.iter()
                        .filter(|w| x_lo <= w.x0 && w.x0 < x_hi)
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .filter(|s| !s.is_empty())
                .collect();
            let (mut region_rows, n, skipped_result) = rows_in_region(
                segs.iter().map(|seg| (seg.as_slice(), cols)),
                spec,
                page.page_no,
                TableLayout::Headed {
                    implicit_columns: header.implicit_columns,
                },
            );
            // Limit the footer filter to this table. Other tables on the page
            // may contain free-text results or have a different layout.
            if parameters {
                let before = region_rows.len();
                region_rows.retain(spaced::is_parameter);
                needs_review |= region_rows.len() != before;
            }
            if generic_ocr {
                for r in &mut region_rows {
                    spaced::repair_range(r);
                }
            }
            rows.extend(region_rows);
            in_tables += n;
            needs_review |= skipped_result;
        }
        if let Some((_, table)) = following {
            header_count += table.headers;
            in_tables += table.lines_in_tables;
            needs_review = true;
            rows.extend(table.rows);
        }
    }
    PageResult {
        rows,
        headers: header_count,
        lines_in_tables: in_tables,
        first_header,
        needs_review,
    }
}

/// A numeric result and a separated reference range give evidence of a table with no labels.
/// A repeated alignment is required before reading any other lines in the same columns.
#[derive(Clone, Copy)]
struct RowAlignment {
    line: usize,
    name_x: f64,
    value_x: f64,
    value_right: f64,
    unit_x: Option<f64>,
    unit_last_x: Option<f64>,
    range_x: Option<f64>,
    known_unit: bool,
}

impl RowAlignment {
    fn matches(self, other: Self) -> bool {
        (self.name_x - other.name_x).abs() <= 36.0
            && ((self.value_x - other.value_x).abs() <= 20.0 || (self.value_right - other.value_right).abs() <= 12.0)
            && match (self.range_x, other.range_x) {
                (Some(a), Some(b)) => (a - b).abs() <= 36.0,
                _ => true,
            }
    }
}

static NUMERIC_CELL: LazyLock<Regex> = LazyLock::new(|| rx(r"^[<>≤≥=]{0,2}\s*[-+]?\d+(?:[.,']\d+)*\*{0,2}$"));
fn is_numeric_or_titre(text: &str) -> bool {
    NUMERIC_CELL.is_match(text) || ownhealth_normalize::parse_titre(text).is_some()
}

static RANGE_START: LazyLock<Regex> =
    LazyLock::new(|| rx(r"^\(?\s*(?:[<>≤≥=]{1,2}\s*[-+]?\d|[-+]?\d[\d.,]*\s*(?:[-–—]|\ba\b)\s*[-+]?\d)"));
static REPORT_FOOTER: LazyLock<Regex> = LazyLock::new(|| {
    rx(
        r"(?:^|[\s(])www\.|\b(?:certificado|firma digital|laboratory director|director del laboratorio|direccion tecnica|accredited clinical laboratory|laboratorio acreditado)\b|\bcontacto?\b.*https?://",
    )
});

fn has_date(text: &str) -> bool {
    reads_as_date(text) || (text.contains('/') && reads_as_date(&text.replace(" /", "/").replace("/ ", "/")))
}

fn is_metadata(text: &str) -> bool {
    // A protocol URL alone can be an in-table row flagged for injection review.
    REPORT_FOOTER.is_match(&fold(text)) || has_date(text) || !label_values(text).is_empty()
}

fn has_result_beside_date(name: &[PWord], value: &[PWord]) -> bool {
    let name = text_of(name);
    if !name.chars().any(char::is_alphabetic) || is_metadata(&name) {
        return false;
    }
    let value = text_of(value);
    if !has_date(&value) {
        return is_value(&value);
    }
    // When the date shares the result column, look for a separate value before it.
    value.match_indices(' ').any(|(i, _)| {
        let (prefix, tail) = value.split_at(i);
        is_value(prefix) && !has_date(prefix) && has_date(tail)
    })
}

// An inferred result line should fit a few cells. Ignore oversized lines instead of
// truncating them into candidates. A unit can span several words when PDF glyphs are split.
const MAX_INFERRED_LINE_WORDS: usize = 128;
const MAX_UNIT_WORDS: usize = 16;

fn row_alignment(i: usize, line: &[PWord]) -> Option<RowAlignment> {
    let mut ranges = (1..line.len())
        .filter(|&j| {
            // RANGE_START only needs the opening parenthesis and the first bounds,
            // e.g. four words for "( 8 - 15".
            line[j].x0 - line[j - 1].x1 >= 6.0
                && RANGE_START.is_match(&fold(&text_of(&line[j..(j + 4).min(line.len())])))
        })
        .peekable();
    for start in 1..line.len() {
        if line[start].x0 - line[start - 1].x1 < 12.0 {
            continue;
        }
        let count = if COMPARATORS.contains(&line[start].text.as_str()) {
            2
        } else {
            1
        };
        let end = start + count;
        let Some(head) = line.get(start..end) else { continue };
        if !is_numeric_or_titre(&text_of(head)) {
            continue;
        }
        let end = if is_split_titre(&line[start..], count) {
            end + 2
        } else {
            end
        };
        while ranges.next_if(|&j| j < end).is_some() {}
        let range = ranges.peek().copied();
        let unit = &line[end..range.unwrap_or(line.len())];
        let known_unit =
            !unit.is_empty() && unit.len() <= MAX_UNIT_WORDS && ownhealth_normalize::to_ucum(&text_of(unit)).is_some();
        if range.is_none() && !known_unit {
            continue;
        }
        let value_right = line[end - 1].x1;
        return Some(RowAlignment {
            line: i,
            name_x: line[0].x0,
            value_x: line[start].x0,
            value_right,
            unit_x: unit.first().filter(|w| w.x0 - value_right >= COL_MARGIN).map(|w| w.x0),
            unit_last_x: unit.last().map(|w| w.x0),
            range_x: range.map(|j| line[j].x0),
            known_unit,
        });
    }
    None
}

fn numeric_result_unit(words: &[PWord], cols: &Region, spec: &TableSpec) -> Option<String> {
    let parts = assign(words, cols);
    let (value, inline_unit, _, _) = split_value(part(&parts, "value"), spec);
    if !is_numeric_or_titre(&text_of(&value)) {
        return None;
    }
    let unit = text_of(if has_part(&parts, "unit") {
        part(&parts, "unit")
    } else {
        &inline_unit
    });
    ownhealth_normalize::to_ucum(&unit).map(|_| unit)
}

pub fn extract_unlabelled(page: &PageModel, spec: &TableSpec, before: Option<f64>) -> Option<Vec<Row>> {
    infer_unlabelled_table(page, spec, before)
        .filter(|table| !table.rows.is_empty())
        .map(|table| table.rows)
}

pub(crate) struct UnlabelledTable {
    pub rows: Vec<Row>,
    pub needs_review: bool,
}

pub(crate) fn infer_unlabelled_table(
    page: &PageModel,
    spec: &TableSpec,
    before: Option<f64>,
) -> Option<UnlabelledTable> {
    let mut lines = group_lines(&page.table_words(), 0.5);
    if let Some(stop) = lines.iter().position(|line| is_stop(&fold(&text_of(line)), spec)) {
        lines.truncate(stop);
    }
    lines.retain(|line| line.len() <= MAX_INFERRED_LINE_WORDS && before.is_none_or(|top| min_top(line) < top));
    // Some multi-page lab reports omit the labels on every page, including the pages
    // with a single test. Require the printed lab title as well as a separated unit there.
    let lab_title = lines.iter().take(10).any(|line| {
        let text = fold(&text_of(line));
        text.contains("analisis clinicos") && (text.contains("hematologia") || text.contains("laboratorio"))
    });
    let seeds: Vec<RowAlignment> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| {
            row_alignment(i, line).filter(|_| {
                // A strip test's numeric reference range is not a quantitative result.
                !is_metadata(&text_of(line)) && qualitative_range_parts(line, spec).is_none()
            })
        })
        .collect();
    let anchor = seeds
        .iter()
        .max_by_key(|a| seeds.iter().filter(|b| a.matches(**b)).count())?;
    let aligned: Vec<_> = seeds.iter().filter(|s| anchor.matches(**s)).collect();
    let (first, last) = (aligned.first()?, aligned.last()?);
    if aligned.len() < 2 && !(lab_title && anchor.unit_x.is_some() && anchor.known_unit) {
        return None;
    }

    let value_x = aligned.iter().map(|a| a.value_x).fold(f64::INFINITY, f64::min);
    let range_x = aligned.iter().filter_map(|a| a.range_x).fold(f64::INFINITY, f64::min);
    let mut cols = vec![("name".into(), 0.0), ("value".into(), value_x)];
    if range_x.is_finite() {
        cols.push(("ref_range".into(), range_x));
    }
    let value_right = aligned.iter().map(|a| a.value_right).fold(f64::NEG_INFINITY, f64::max);
    let unit_x = aligned
        .iter()
        .filter_map(|a| a.unit_x)
        .filter(|x| x - COL_MARGIN >= value_right)
        .min_by(f64::total_cmp);
    let shared_range_fits = range_x - COL_MARGIN >= value_right;
    let shared_units_fit = aligned.iter().all(|seed| {
        let before_range = seed.unit_last_x.is_none_or(|x| x < range_x - COL_MARGIN);
        let fits_unit_column = match (unit_x, seed.unit_x) {
            (Some(shared), Some(start)) => start >= shared - COL_MARGIN,
            (Some(shared), None) => seed.unit_last_x.is_none_or(|last| last < shared - COL_MARGIN),
            (None, _) => true,
        };
        before_range && fits_unit_column
    });
    if !shared_range_fits || !shared_units_fit {
        // Keep each numeric seed on its own boundaries. Between the seeds, a known
        // qualitative test can still have a legible name and value without a range.
        let mut rows = Vec::new();
        let mut seeds = aligned.iter().peekable();
        for (line_no, line) in lines.iter().enumerate().take(last.line + 1).skip(first.line) {
            let cols = if let Some(seed) = seeds.next_if(|seed| seed.line == line_no) {
                let mut cols = vec![("name".into(), seed.name_x), ("value".into(), seed.value_x)];
                if let (Some(unit), Some(range)) = (seed.unit_x, seed.range_x)
                    && unit >= range
                {
                    // Keep the value separate from cells whose order is uncertain.
                    cols.push(("annotation".into(), range));
                } else {
                    if let Some(x) = seed.unit_x {
                        cols.push(("unit".into(), x));
                    }
                    if let Some(x) = seed.range_x {
                        cols.push(("ref_range".into(), x));
                    }
                }
                cols
            } else if let Some(parts) = qualitative_range_parts(line, spec) {
                parts.into_iter().map(|(kind, words)| (kind, words[0].x0)).collect()
            } else {
                let Some(value) = (1..line.len()).find(|&start| {
                    (line[0].x0 - anchor.name_x).abs() <= 36.0
                        && (line[start].x0 - anchor.value_x).abs() <= 20.0
                        && line[start].x0 - line[start - 1].x1 >= COL_MARGIN
                        && known_analyte_name(&line[..start])
                        && ownhealth_normalize::text::text_code(&fold(&text_of(&line[start..]))).is_some()
                }) else {
                    continue;
                };
                vec![("name".into(), line[0].x0), ("value".into(), line[value].x0)]
            };
            rows.extend(
                rows_in_region(
                    std::iter::once((line.as_slice(), &cols)),
                    spec,
                    page.page_no,
                    TableLayout::Unlabelled,
                )
                .0,
            );
        }
        return Some(UnlabelledTable {
            rows,
            needs_review: true,
        });
    }
    if let Some(x) = unit_x {
        cols.push(("unit".into(), x));
    }

    // Read rows with the same name alignment, including ambiguous results bracketed by
    // recognised rows. End matter and prose in the right-hand columns are not test rows.
    let mut body: Vec<(&[PWord], Option<Region>)> = Vec::new();
    let mut last_result = last.line;
    let mut needs_review = false;
    let body_start = first.line.saturating_sub(4);
    let mut aligned = aligned
        .iter()
        .copied()
        .skip_while(|seed| seed.line < body_start)
        .peekable();
    for (i, line) in lines.iter().enumerate().skip(body_start) {
        let row_seed = aligned.next_if(|seed| seed.line == i);
        let left = line.first()?;
        if left.top > page.height - 36.0 {
            break;
        }
        let row_value_x = row_seed.map_or(value_x, |seed| seed.value_x);
        let value_start = line.iter().position(|w| w.x0 >= row_value_x - COL_MARGIN);
        let line_text = text_of(line);
        if is_metadata(&line_text) {
            needs_review |= (first.line..=last.line).contains(&i) && value_start.is_some();
            if !needs_review && (left.x0 - anchor.name_x).abs() <= 36.0 && has_date(&line_text) {
                let nearby = if i < first.line {
                    min_top(&lines[first.line]) - max_bottom(line) <= 48.0
                } else {
                    min_top(line) - max_bottom(&lines[last_result]) <= 48.0
                };
                if nearby {
                    let parts = assign(line, &cols);
                    needs_review |= has_result_beside_date(part(&parts, "name"), part(&parts, "value"));
                }
            }
            continue;
        }
        match value_start {
            None if section_like(line) && left.x0 <= anchor.name_x + 40.0 => body.push((line, None)),
            Some(0)
                if i > first.line
                    && i <= last.line + 2
                    && left.x0 >= range_x - COL_MARGIN
                    && body.last().is_some_and(|(prev, _)| {
                        let top = min_top(line);
                        top - max_bottom(prev) < TIGHT * (max_bottom(line) - top).max(1.0)
                    }) =>
            {
                body.push((line, None));
            }
            Some(start) if start > 0 && (left.x0 - anchor.name_x).abs() <= 36.0 => {
                let value = &line[start..];
                let detached_flag = start > 1 && spec.is_flag(&line[start - 1].text);
                let clear_gap = value[0].x0 - line[start - 1].x1 >= COL_MARGIN || detached_flag;
                if !clear_gap {
                    needs_review |= (first.line..=last.line).contains(&i);
                    continue;
                }
                let known_name = || {
                    let name = text_of(&line[..start - usize::from(detached_flag)]);
                    ownhealth_normalize::tables::aliases().contains_key(&ownhealth_normalize::tables::fold(&name))
                };
                let supported = if i < first.line {
                    // A known test with a numeric result and unit can sit just above the first seed.
                    let nearby = min_top(&lines[first.line]) - max_bottom(line) <= 48.0;
                    nearby && known_name() && numeric_result_unit(value, &cols, spec).is_some()
                } else if i <= last.line {
                    true
                } else {
                    let nearby = min_top(line) - max_bottom(&lines[last_result]) <= 48.0;
                    let range = value
                        .iter()
                        .position(|w| w.x0 >= range_x - COL_MARGIN)
                        .map(|j| text_of(&value[j..]));
                    let has_range = range.as_deref().is_some_and(|r| RANGE_START.is_match(&fold(r)));
                    let value_text = text_of(value);
                    (nearby && (has_range || is_value(&value_text) || is_pending(&value_text)))
                        || (known_name()
                            && range.as_deref().is_some_and(|r| {
                                numeric_result_unit(value, &cols, spec).is_some_and(|unit| {
                                    ownhealth_normalize::parse_range(
                                        r,
                                        spec.locale.as_deref().unwrap_or(SPANISH_LOCALE),
                                        Some(&unit),
                                    )
                                    .is_ok_and(|ranges| ranges.iter().any(|r| r.low.is_some() || r.high.is_some()))
                                })
                            }))
                };
                if supported {
                    if is_value(&text_of(value)) {
                        last_result = last_result.max(i);
                    }
                    // A shifted seed can put part of its name past the shared value boundary.
                    let row_cols = (row_value_x != value_x).then(|| {
                        let mut row_cols = cols.clone();
                        row_cols[1].1 = row_value_x;
                        row_cols
                    });
                    body.push((line, row_cols));
                }
            }
            Some(_) if (first.line..=last.line).contains(&i) => needs_review = true,
            _ => {}
        }
    }
    let (rows, _, _) = rows_in_region(
        body.iter()
            .map(|(line, own_cols)| (*line, own_cols.as_ref().unwrap_or(&cols))),
        spec,
        page.page_no,
        TableLayout::Unlabelled,
    );
    (needs_review || !rows.is_empty()).then_some(UnlabelledTable { rows, needs_review })
}

// A date in the value column of a known qualitative test still needs review.
fn ordinal_date_cell(parts: &Parts) -> bool {
    reads_as_date(&text_of(part(parts, "value")))
        && {
            let name = ownhealth_normalize::tables::fold(&text_of(part(parts, "name")));
            ownhealth_normalize::tables::aliases()
                .get(&name)
                .is_some_and(|aliases| {
                    aliases.iter().any(|a| {
                        ownhealth_normalize::tables::codes_by_group()
                            .get(&a.alias_group)
                            .is_some_and(|codes| codes.iter().any(|c| matches!(c.scale.as_str(), "Ord" | "Nom")))
                    })
                })
        }
        && !is_metadata(&text_of(
            &parts
                .iter()
                .filter(|(kind, _)| kind != "value" && kind != "annotation")
                .flat_map(|(_, words)| words.iter().cloned())
                .collect::<Vec<_>>(),
        ))
}

enum TableLayout {
    Headed { implicit_columns: bool },
    Unlabelled,
}

fn rows_in_region<'a>(
    segs: impl IntoIterator<Item = (&'a [PWord], &'a Region)>,
    spec: &TableSpec,
    page_no: i32,
    layout: TableLayout,
) -> (Vec<Row>, usize, bool) {
    let headed = matches!(layout, TableLayout::Headed { .. });
    let implicit_columns = !matches!(
        layout,
        TableLayout::Headed {
            implicit_columns: false
        }
    );
    let mut items: Vec<(&str, &[PWord], Parts, &Region)> = Vec::new();
    let mut skipped_result = false;
    let mut last_bottom: Option<f64> = None;
    let mut pitch: Option<f64> = None;
    let mut after_gap = false;
    for (seg, cols) in segs {
        let line_text = text_of(seg);
        let folded = fold(&line_text);
        let txt = strip(&folded);
        // Page numbering can sit between two results in a headed table.
        if headed && txt.starts_with("pagina ") {
            continue;
        }
        if is_stop(txt, spec) {
            break;
        }
        let top = min_top(seg);
        if let (Some(lb), Some(p)) = (last_bottom, pitch)
            && p != 0.0
            && top - lb > 4.0 * p
        {
            // a wide gap: maybe a footer, maybe more of the table. From here on only lines that read as
            // clean results count, so a footer adds no noise and a late row is still not lost.
            after_gap = true;
        }
        if spec.skip.iter().any(|s| txt.starts_with(s.as_str())) {
            items.push(("note", seg, Vec::new(), cols));
            last_bottom = Some(max_bottom(seg));
            continue;
        }
        let mut parts = if implicit_columns {
            qualitative_range_parts(seg, spec).unwrap_or_else(|| assign(seg, cols))
        } else {
            assign(seg, cols)
        };
        if implicit_columns && region_get(cols, "name").is_some_and(|x| x > 0.0) {
            assign_qualitative_boundary(seg, cols, &mut parts);
        }
        let value = part(&parts, "value");
        let name = part(&parts, "name");
        // A validation date or signature belongs to the result when it sits in its
        // annotation column. Check the entire line for a standalone footer.
        let row_text = if !name.is_empty() && !value.is_empty() && has_part(&parts, "annotation") {
            let result_words: Vec<_> = parts
                .iter()
                .filter(|(kind, _)| kind != "annotation")
                .flat_map(|(_, words)| words.iter().cloned())
                .collect();
            text_of(&result_words)
        } else {
            line_text
        };
        // In a headed coagulation table "Paciente" can label the measured clotting time.
        let patient_time = !implicit_columns
            && fold(&text_of(name)) == "paciente"
            && NUMERIC_CELL.is_match(&text_of(value))
            && ownhealth_normalize::to_ucum(&text_of(part(&parts, "unit"))).as_deref() == Some("s")
            && RANGE_START.is_match(&fold(&text_of(part(&parts, "ref_range"))));
        if is_metadata(&row_text) && !patient_time {
            // A date with no column heading can make a result look like metadata.
            if headed && has_date(&row_text) && has_result_beside_date(name, value) {
                skipped_result = true;
                continue;
            }
            if implicit_columns || !ordinal_date_cell(&parts) {
                continue;
            }
        }
        if implicit_columns {
            if region_get(cols, "name").is_some_and(|x| x > 0.0 && seg[0].x0 > x + 36.0)
                && region_get(cols, "value").is_some_and(|x| seg[0].x0 < x - COL_MARGIN)
            {
                continue;
            }
            if let (Some(n), Some(v)) = (name.last(), value.first())
                && v.x0 - n.x1 < COL_MARGIN
                && !is_value(&text_of(value))
            {
                items.push(("note", seg, Vec::new(), cols));
                continue;
            }
        }
        let value_text = text_of(value);
        let has_name = !part(&parts, "name").is_empty();
        let others: Vec<&str> = parts.iter().map(|(k, _)| k.as_str()).filter(|k| *k != "name").collect();
        let limit_line = is_limit_line(&parts);
        let kind = if limit_line && others.is_empty() {
            "limit"
        } else if has_name && !value_text.is_empty() && is_pending(&value_text) {
            "pending"
        } else if has_name && !value_text.is_empty() {
            "result"
        } else if has_name && others.is_empty() {
            "name_only"
        } else if !has_name && others.iter().all(|k| *k == "ref_range" || *k == "unit") {
            "range_only"
        } else if !has_name && !value_text.is_empty() {
            // the name sits on the line above (wrapped name, value on the second line)
            "value_only"
        } else {
            "orphan"
        };
        let has_range_or_unit = has_part(&parts, "unit") || has_part(&parts, "ref_range");
        let clean = kind == "pending"
            || (kind == "result"
                && is_value(&value_text)
                && (has_range_or_unit || (implicit_columns && region_get(cols, "unit").is_none())));
        let h = (max_bottom(seg) - top).max(1.0);
        let tight_range = kind == "range_only"
            && items.last().is_some_and(|(previous, words, _, _)| {
                matches!(*previous, "result" | "value_only" | "range_only" | "limit")
                    && top - max_bottom(words) < TIGHT * h
            });
        if after_gap && !clean && !tight_range && !limit_line {
            continue;
        }
        if let Some(lb) = last_bottom
            && kind == "result"
        {
            let gap = top - lb;
            pitch = Some(pitch.map_or(gap + h, |p| p.min(gap + h)));
        }
        items.push((kind, seg, parts, cols));
        last_bottom = Some(max_bottom(seg));
    }

    // The nearest result above and below a line with only a limit: either can be the limited one.
    let limits: Vec<bool> = items.iter().map(|(_, _, parts, _)| is_limit_line(parts)).collect();
    let beside_limit_line = |i: usize| {
        let row_or_limit = |j: &usize| limits[*j] || !matches!(items[*j].0, "note" | "range_only" | "name_only");
        let above = (0..i).rev().find(row_or_limit);
        let below = (i + 1..items.len()).find(row_or_limit);
        above.into_iter().chain(below).any(|j| limits[j])
    };

    let mut rows: Vec<Row> = Vec::new();
    let mut section: Option<String> = None;
    let mut section_start = 0;
    let mut pending_prefix: Vec<PWord> = Vec::new();
    for i in 0..items.len() {
        let (kind, seg, ref parts, cols) = items[i];
        let mut kind = kind;
        let (top, bottom) = (min_top(seg), max_bottom(seg));
        let h = if bottom - top == 0.0 { 1.0 } else { bottom - top };
        // a limit alone in the name column is no neighbour: the lines around it join as if it were not there
        let prev = (0..i).rev().find(|&j| items[j].0 != "limit");
        let nxt = (i + 1..items.len()).find(|&j| items[j].0 != "limit");
        let tight =
            |from: usize, to: usize| (from..to).all(|j| min_top(items[j + 1].1) - max_bottom(items[j].1) < TIGHT * h);
        let tight_above = prev.is_some_and(|p| tight(p, i));
        let tight_below = nxt.is_some_and(|n| tight(i, n));
        let prev_kind = prev.map(|p| items[p].0);
        if kind == "note" {
            if let Some(r) = rows.last_mut() {
                r.notes.push(text_of(seg));
            }
            continue;
        }
        // its words are no section and no name; in another column they keep their own row
        if kind == "limit" {
            continue;
        }
        if kind == "name_only" {
            if section_like(seg) && !(tight_above && matches!(prev_kind, Some("result" | "pending"))) {
                section = Some(text_of(seg));
                section_start = rows.len();
            } else if tight_below && nxt.is_some_and(|n| items[n].0 == "value_only") {
                pending_prefix = seg.to_vec();
            } else if tight_above && !rows.is_empty() && matches!(prev_kind, Some("result" | "pending" | "value_only"))
            {
                if let Some(r) = rows.last_mut() {
                    r.words.extend(seg.iter().cloned());
                    let old = r
                        .cells
                        .get("name")
                        .cloned()
                        .unwrap_or_else(|| Cell::new(String::new(), None, 0.0));
                    let mut parts_b: Vec<[f64; 4]> = old.bbox.into_iter().collect();
                    parts_b.push(boxes(seg));
                    r.cells.set(
                        "name",
                        Cell::new(
                            format!("{} {}", old.text, text_of(seg)),
                            Some(union(&parts_b)),
                            old.conf.min(0.98),
                        ),
                    );
                }
            } else {
                section = Some(text_of(seg));
                section_start = rows.len();
            }
            continue;
        }
        if kind == "range_only" {
            if rows.len() > section_start && tight_above {
                if let Some(r) = rows.last_mut() {
                    let mut rng: Vec<PWord> = part(parts, "ref_range").to_vec();
                    rng.extend(part(parts, "unit").iter().cloned());
                    r.words.extend(seg.iter().cloned());
                    let old = r.cells.get("ref_range").cloned();
                    let mut parts_b: Vec<[f64; 4]> = old.as_ref().and_then(|o| o.bbox).into_iter().collect();
                    parts_b.push(boxes(&rng));
                    let text = match &old {
                        Some(o) => format!("{} {}", o.text, text_of(&rng)),
                        None => text_of(&rng),
                    };
                    r.cells.set(
                        "ref_range",
                        Cell::new(text, Some(union(&parts_b)), old.map_or(1.0, |o| o.conf)),
                    );
                }
                continue;
            }
            kind = "orphan";
        }
        if kind == "value_only" {
            let value_text = text_of(part(parts, "value"));
            kind = if pending_prefix.is_empty() {
                "orphan"
            } else if is_pending(&value_text) {
                "pending"
            } else {
                "result"
            };
        }
        let mut row = make_row(kind, seg, parts, cols, spec, page_no, &pending_prefix);
        pending_prefix.clear();
        row.specimen = specimen_of(section.as_deref());
        row.section = section.clone();
        if beside_limit_line(i)
            && let Some(mut cell) = row.cells.get("value").cloned()
            && VALUE_RE.is_match(&fold(&cell.text))
        {
            cell.conf = cell.conf.min(0.8);
            row.cells.set("value", cell);
        }
        rows.push(row);
    }

    // Use the complete row, including words added by a wrapped name or range.
    for row in &mut rows {
        let max_conf = if row.words.iter().any(PWord::has_unmapped) {
            0.5
        } else if implicit_columns {
            INFERRED_MAX_CONF
        } else {
            1.0
        };
        if max_conf < 1.0
            && let Some(mut cell) = row.cells.get("value").cloned()
        {
            cell.conf = cell.conf.min(max_conf);
            row.cells.set("value", cell);
        }
    }
    (rows, items.len(), skipped_result)
}

fn make_row(
    kind: &str,
    seg: &[PWord],
    parts: &Parts,
    cols: &Region,
    spec: &TableSpec,
    page_no: i32,
    prefix: &[PWord],
) -> Row {
    let mut cells = Cells::default();
    let mut words: Vec<PWord> = seg.to_vec();
    words.extend(prefix.iter().cloned());
    let value_part = part(parts, "value");
    let mut name_part = part(parts, "name");
    let (value_words, unit_words, mut flag_words, mut spilled) = split_value(value_part, spec);
    if let [.., previous, flag] = name_part
        && !value_words.is_empty()
        && spec.is_flag(&flag.text)
        && flag.x0 - previous.x1 > FLAG_GAP
    {
        flag_words.push(flag.clone());
        name_part = &name_part[..name_part.len() - 1];
    }
    let limit = if is_written_limit(&spilled, name_part, &value_words) {
        std::mem::take(&mut spilled)
    } else {
        Vec::new()
    };
    let mut name_words: Vec<PWord> = prefix.to_vec();
    name_words.extend(name_part.iter().cloned());
    name_words.extend(spilled.iter().cloned());
    if !name_words.is_empty() {
        let mut conf: f64 = if prefix.is_empty() { 1.0 } else { 0.98 };
        if !spilled.is_empty() || straddles(name_part, "name", cols) {
            conf = conf.min(0.8);
        }
        let name = if prefix.is_empty() {
            line_text(&name_words)
        } else {
            text_of(&name_words)
        };
        cells.set("name", Cell::new(name, Some(boxes(&name_words)), conf));
    } else {
        cells.set("name", Cell::new(String::new(), None, 0.0));
    }
    let vtext = text_of(&value_words);
    let mut vconf: f64 = if kind == "pending" {
        1.0
    } else if value_words.is_empty() {
        0.0
    } else if !is_value(&vtext) {
        0.5
    } else if value_words.iter().filter(|w| NUMBER_RE.is_match(&w.text)).count() > 1 {
        0.6 // two numbers in one value cell: ambiguous
    } else {
        1.0
    };
    if !value_words.is_empty() && straddles(value_part, "value", cols) {
        vconf = vconf.min(0.8);
    }
    // a limit in words waits for a person, in the cell or beside it
    let beside = || {
        ["flag", "annotation"].iter().any(|k| holds_limit_words(part(parts, k)))
            || unit_holds_limit_words(part(parts, "unit"))
            || unit_holds_limit_words(&unit_words)
    };
    if !limit.is_empty() || (VALUE_RE.is_match(&fold(&vtext)) && beside()) {
        vconf = vconf.min(0.8);
    }
    if kind == "orphan" {
        vconf = vconf.min(0.5);
    }
    let name_all_bold = if name_part.is_empty() {
        false
    } else {
        name_part.iter().all(|w| w.bold)
    };
    let printed = [limit, value_words.clone()].concat();
    let mut vcell = Cell::new(text_of(&printed), (!printed.is_empty()).then(|| boxes(&printed)), vconf);
    vcell.bold = !printed.is_empty() && printed.iter().all(|w| w.bold) && !name_all_bold;
    let value_bbox = vcell.bbox;
    cells.set("value", vcell);
    if let Some(annotation) = ownhealth_normalize::text::result_annotation(&vtext) {
        cells.set("annotation", Cell::new(annotation.into(), value_bbox, vconf));
    }
    let unit_col = part(parts, "unit");
    let ucell = if !unit_col.is_empty() && !unit_words.is_empty() {
        Cell::new(text_of(unit_col), Some(boxes(unit_col)), 0.7) // unit printed twice
    } else if !unit_col.is_empty() {
        Cell::new(text_of(unit_col), Some(boxes(unit_col)), 1.0)
    } else if !unit_words.is_empty() {
        Cell::new(text_of(&unit_words), Some(boxes(&unit_words)), 1.0)
    } else {
        let numeric = !value_words.is_empty() && VALUE_RE.is_match(&fold(&vtext));
        Cell::new(String::new(), None, if numeric { 0.97 } else { 1.0 })
    };
    cells.set("unit", ucell);
    let mut rng: Vec<PWord> = part(parts, "ref_range").to_vec();
    rng.sort_by(|a, b| a.x0.total_cmp(&b.x0));
    // an unheaded flag column right of the range: "70 - 110      H"
    if region_get(cols, "flag").is_none()
        && rng.len() > 1
        && spec.is_flag(&rng[rng.len() - 1].text)
        && rng[rng.len() - 1].x0 - rng[rng.len() - 2].x1 > FLAG_GAP
        && let Some(w) = rng.pop()
    {
        flag_words.push(w);
    }
    if !rng.is_empty() {
        cells.set("ref_range", Cell::new(text_of(&rng), Some(boxes(&rng)), 1.0));
    }
    let mut flags: Vec<PWord> = part(parts, "flag").to_vec();
    flags.extend(flag_words);
    if !flags.is_empty() {
        let text = flags.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
        cells.set("flag", Cell::new(text, Some(boxes(&flags)), 1.0));
    }
    Row {
        page_no,
        kind: if kind == "pending" { "pending" } else { "result" }.into(),
        cells,
        words,
        section: None,
        specimen: None,
        notes: Vec::new(),
    }
}
