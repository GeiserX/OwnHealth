//! Rule-based document classifier (`ingest/classify.py`, ingestion.md 5). No model.
//!
//! From the text lines of a document's first pages it guesses the document type, the language, the
//! patient block (name, birth date, sample id), the collection and report dates, and the report
//! status. Every guess is shown to the person, who confirms or corrects it; nothing here is a fact.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
use regex::Regex;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::canonical_combining_class;

use crate::py::{az, count_bounded, has_bounded, strip_chars};

pub const DOC_TYPES: [&str; 6] = [
    "lab_report",
    "imaging_report",
    "discharge",
    "prescription",
    "genomics",
    "other",
];

const TYPE_WORDS: [(&str, &[&str]); 5] = [
    (
        "lab_report",
        &[
            "hemograma",
            "analisis clinicos",
            "valores de normalidad",
            "bioquimica",
            "laboratorio",
            "valores de referencia",
            "intervalo de referencia",
            "laboratory",
            "lab results",
            "reference range",
            "reference interval",
            "haematology",
            "hematology",
            "laborbefund",
            "referenzbereich",
            "normbereich",
            "blutbild",
            "klinische chemie",
            "laboratoire",
            "valeurs de reference",
            "valeurs usuelles",
            "biochimie",
            "hematologie",
            "analyses",
        ],
    ),
    (
        "imaging_report",
        &[
            "radiologia",
            "ecografia",
            "resonancia",
            "tomografia",
            "radiografia",
            "informe radiologico",
            "radiology",
            "ultrasound",
            "mri",
            "ct scan",
            "x-ray",
            "rontgen",
            "sonographie",
            "mrt",
            "radiologie",
            "echographie",
            "irm",
            "scanner",
            "impression:",
            "hallazgos",
            "findings",
        ],
    ),
    (
        "discharge",
        &[
            "informe de alta",
            "alta hospitalaria",
            "discharge summary",
            "discharge letter",
            "entlassungsbericht",
            "entlassbrief",
            "compte rendu d'hospitalisation",
            "lettre de sortie",
            "fecha de ingreso",
            "admission",
        ],
    ),
    (
        "prescription",
        &[
            "receta",
            "prescripcion",
            "posologia",
            "prescription",
            "rx",
            "dosage",
            "rezept",
            "verordnung",
            "ordonnance",
            "posologie",
        ],
    ),
    (
        "genomics",
        &[
            "genotipo",
            "genomica",
            "farmacogenetica",
            "genotype",
            "pharmacogenomic",
            "pharmacogenetic",
            "rsid",
            "vcf",
            "genetik",
            "genotyp",
            "genetique",
            "sequencage",
            "haplotype",
            "diplotype",
        ],
    ),
];

/// Locale of Spanish text on the source PDF.
pub(crate) const SPANISH_LOCALE: &str = "es";

const LANG_WORDS: [(&str, &[&str]); 4] = [
    (
        SPANISH_LOCALE,
        &[
            "de",
            "la",
            "el",
            "los",
            "las",
            "del",
            "y",
            "resultado",
            "paciente",
            "fecha",
            "unidades",
            "prueba",
            "valores",
            "referencia",
            "informe",
            "muestra",
        ],
    ),
    (
        "en",
        &[
            "the",
            "and",
            "of",
            "result",
            "results",
            "patient",
            "date",
            "units",
            "test",
            "reference",
            "range",
            "report",
            "sample",
            "collected",
        ],
    ),
    (
        "de",
        &[
            "der",
            "die",
            "das",
            "und",
            "ergebnis",
            "einheit",
            "datum",
            "untersuchung",
            "referenzbereich",
            "befund",
            "seite",
            "geb",
        ],
    ),
    (
        "fr",
        &[
            "le",
            "les",
            "des",
            "et",
            "du",
            "resultat",
            "unite",
            "valeurs",
            "analyse",
            "patient",
            "date",
            "prelevement",
            "naissance",
            "page",
        ],
    ),
];

const LABELS: [(&str, &[&str]); 8] = [
    (
        "name",
        &[
            "apellidos y nombre",
            "nombre y apellidos",
            "paciente",
            "nombre",
            "patient(in)",
            "patientin",
            "patient(e)",
            "patient",
            "name",
            "nom",
        ],
    ),
    // Spanish public health labs print the surnames apart from the given name; `classify` joins them
    (
        "surname",
        &[
            "apellidos",
            "apellido",
            "primer apellido",
            "1er apellido",
            "1o apellido",
            "apellido 1",
            // longer than the `paciente` inside them, so the surname label is read first
            "apellido del paciente",
            "apellido de la paciente",
        ],
    ),
    ("surname2", &["segundo apellido", "2o apellido", "apellido 2"]),
    (
        "birth",
        &[
            "f. nacimiento",
            "f.nacimiento",
            "fecha de nacimiento",
            "fecha nacimiento",
            "f. de nacimiento",
            "f. de nac.",
            "f. de nac",
            "fecha de nac.",
            "fecha de nac",
            "nacimiento",
            "f. nac.",
            "f. nac",
            "f.nac.",
            "f.nac",
            "fecha nac.",
            "fecha nac",
            "date of birth",
            "birth date",
            "dob",
            "born",
            "geb.-datum",
            "geburtsdatum",
            "geb.",
            "ne(e) le",
            "nee le",
            "ne le",
            "date de naissance",
        ],
    ),
    (
        "sample",
        &[
            "n.o muestra",
            "no muestra",
            "n.o de muestra",
            "muestra",
            "sample id",
            "specimen id",
            "sample",
            "accession",
            "probennummer",
            "probe-nr.",
            "auftragsnr.",
            "auftrag",
            "no echantillon",
            "echantillon",
            "dossier",
            "informe",
            "report id",
            "report",
            "befund-nr.",
        ],
    ),
    (
        "collected",
        &[
            "fecha de toma",
            "fecha de extraccion",
            "fecha extraccion",
            "f. extraccion",
            "fecha toma",
            "collected",
            "collected date/time",
            "collection date/time",
            "collection date",
            "date collected",
            "entnahmedatum",
            "entnahme",
            "abnahme",
            "date de prelevement",
            "preleve le",
            "prelevement",
        ],
    ),
    (
        "reported",
        &[
            "fecha de informe",
            "fecha de emision",
            "fecha validacion",
            "fecha de validacion",
            "reported",
            "report date",
            "befunddatum",
            "ausgestellt",
            "edite le",
            "date d'edition",
            "date du compte rendu",
        ],
    ),
    // Never read: they end the value of the label before them, so a doctor's name or the cover type
    // printed after the patient's name on the same line is not taken as part of it.
    (
        "other",
        &[
            "medico responsable",
            "medico solicitante",
            "medico",
            "medica",
            "doctor",
            "doctora",
            "facultativo",
            "responsable",
            "solicitante",
            "peticionario",
            "physician",
            "servicio",
            "cobertura",
            "sexo",
            "edad",
            "nhc",
            "dni",
            "procedencia",
            // end a birth label's search: `Lugar de nacimiento: MURCIA` is no date
            "lugar de nacimiento",
            "pais de nacimiento",
            "provincia de nacimiento",
            "localidad de nacimiento",
            "municipio de nacimiento",
        ],
    ),
];

/// A name label right after one of these words names the doctor, not the patient (`Médico del paciente:`).
const STAFF: [&str; 12] = [
    "medico",
    "medica",
    "doctor",
    "doctora",
    "dr",
    "dra",
    "facultativo",
    "facultativa",
    "responsable",
    "solicitante",
    "peticionario",
    "physician",
];

/// A line under a lone name label that holds one of these names a place or a department, not the patient.
const INSTITUTION: [&str; 15] = [
    "hospital",
    "centro",
    "clinica",
    "servicio",
    "laboratorio",
    "laboratorios",
    "urgencias",
    "consulta",
    "consultas",
    "unidad",
    "resultados",
    "analisis",
    "hematologia",
    "microbiologia",
    "orina",
];

/// Words that join a label's parts (`Nombre del médico`); a label whose value is only these is part of
/// a longer label, not a value.
const CONNECTORS: [&str; 10] = ["de", "del", "la", "el", "y", "e", "of", "the", "and", "du"];

/// The name labels that name the patient by themselves: a staff word claims one only through a connector
/// (`Médico del paciente:`).
const PATIENT_LABELS: [&str; 5] = ["paciente", "patient", "patient(in)", "patientin", "patient(e)"];

/// The name-like kinds: the patient's name and surnames.
const NAME_KINDS: [&str; 3] = ["name", "surname", "surname2"];

/// The kinds a label can say belong to someone else: the name-like ones and the birth date.
const WHOSE_KINDS: [&str; 4] = ["name", "surname", "surname2", "birth"];

const STATUS: [(&str, &[&str]); 2] = [
    (
        "amended",
        &[
            "rectificado",
            "informe corregido",
            "corregido",
            "amended",
            "corrected report",
            "korrigiert",
            "berichtigt",
            "rectifie",
            "compte rendu modifie",
        ],
    ),
    (
        "preliminary",
        &[
            "provisional",
            "preliminar",
            "preliminary",
            "vorlaufig",
            "provisoire",
            "partiel",
        ],
    ),
];

const MONTHS: &[(&str, u32)] = &[
    ("jan", 1),
    ("january", 1),
    ("enero", 1),
    ("ene", 1),
    ("januar", 1),
    ("janvier", 1),
    ("janv", 1),
    ("feb", 2),
    ("february", 2),
    ("febrero", 2),
    ("februar", 2),
    ("fevrier", 2),
    ("fevr", 2),
    ("mar", 3),
    ("march", 3),
    ("marzo", 3),
    ("marz", 3),
    ("mars", 3),
    ("apr", 4),
    ("april", 4),
    ("abril", 4),
    ("abr", 4),
    ("avril", 4),
    ("avr", 4),
    ("may", 5),
    ("mayo", 5),
    ("mai", 5),
    ("jun", 6),
    ("june", 6),
    ("junio", 6),
    ("juni", 6),
    ("juin", 6),
    ("jul", 7),
    ("july", 7),
    ("julio", 7),
    ("juli", 7),
    ("juillet", 7),
    ("juil", 7),
    ("aug", 8),
    ("august", 8),
    ("agosto", 8),
    ("ago", 8),
    ("aout", 8),
    ("sep", 9),
    ("sept", 9),
    ("september", 9),
    ("septiembre", 9),
    ("septembre", 9),
    ("oct", 10),
    ("october", 10),
    ("octubre", 10),
    ("oktober", 10),
    ("octobre", 10),
    ("okt", 10),
    ("nov", 11),
    ("november", 11),
    ("noviembre", 11),
    ("novembre", 11),
    ("dec", 12),
    ("december", 12),
    ("diciembre", 12),
    ("dic", 12),
    ("dezember", 12),
    ("decembre", 12),
    ("dez", 12),
];

fn month(name: &str) -> Option<u32> {
    MONTHS.iter().find(|(m, _)| *m == name).map(|(_, n)| *n)
}

fn rx(p: &str) -> Regex {
    Regex::new(p).unwrap_or_else(|e| panic!("bad built-in pattern {p}: {e}"))
}

static DATE_NUM: LazyLock<Regex> =
    LazyLock::new(|| rx(r"\b(\d{1,2})[./-](\d{1,2})[./-](\d{4})\b|\b(\d{4})-(\d{2})-(\d{2})\b"));
static DATE_WORD: LazyLock<Regex> =
    LazyLock::new(|| rx(r"\b(\d{1,2})\.?\s+([a-z]{3,10})\.?\s+(\d{4})\b|\b([a-z]{3,10})\.?\s+(\d{1,2}),\s*(\d{4})\b"));
/// A clock with optional seconds (`08:15`, `08h15`, `08:15:30`) and a 12-hour clock's `am` or `pm`,
/// spaced or attached (`8:15 p. m.`, `08:15PM`). One token, so an attached `pm` cannot push the match
/// past the clock to the digits of a zone offset.
static TIME: LazyLock<Regex> =
    LazyLock::new(|| rx(r"\b([01]?\d|2[0-3])[:h]([0-5]\d)(?::([0-5]\d))?(?:\s*([ap])\.?\s?m\b\.?|\b)"));
/// A zone printed right after a clock: `UTC+2`, `GMT -05:00`, `+0200`, `-03:00`, or a common abbreviation.
static ZONE: LazyLock<Regex> = LazyLock::new(|| {
    rx(
        r"^\s*(?:(?:utc|gmt)\s*[+-]\s*(\d{1,2})(?::?(\d{2}))?|[+-](\d{2}):?(\d{2})|(cet|cest|wet|west|eet|eest|bst|est|edt|cst|cdt|mst|mdt|pst|pdt)\b)",
    )
});
static AZ_RUN: LazyLock<Regex> = LazyLock::new(|| rx(r"[a-z]+"));
static TWO_LETTERS: LazyLock<Regex> = LazyLock::new(|| rx(r"[A-Za-zÀ-ÿ]{2}"));
static DIGIT: LazyLock<Regex> = LazyLock::new(|| rx(r"\d"));
/// `de`, `del`, `de la`, or two of them joined by a slash (`del/de la tutor/a`), folded.
const DE: &str = r"(?:de la|del|de)(?:\s*/\s*(?:de la|del|de))?";
/// The people besides the patient a label can name, folded, singular or plural (`del tutor/a`, `(madre)`).
const ROLES: &str =
    r"(?:tutora?|titular|padre|madre|progenitora?|representante|responsable|acompanante|familiar)(?:e?s)?\b";
/// `del tutor legal:` after a name or birth label: the label names someone else (`Nombre del titular:`,
/// `F. Nac. del padre/madre:`), up to five words joined by single spaces, so a column gap ends it.
/// Without the colon the words are a surname that starts with `de` (`DEL RÍO ORTEGA`).
static OF_WHOM: LazyLock<Regex> =
    LazyLock::new(|| rx(&format!(r"^\s*{DE}\s+([a-z0-9/-]+(?: [a-z0-9/-]+){{0,4}})\s*:")));
/// `del tutor`, or `tutor` alone, after a line-start label with no colon names someone else all the same
/// (`Apellidos del tutor RIVERA ORTEGA`, `Nombre tutor: ...`), also with an ordinal (`del 2º tutor`).
static ROLE: LazyLock<Regex> = LazyLock::new(|| rx(&format!(r"^\s*(?:{DE}\s+)?(?:\d+[a-z]{{0,2}}\s+)?{ROLES}")));
/// A heading line over someone else's block (`DATOS DEL TUTOR LEGAL`, `Datos de la madre:`), folded.
static THEIR_HEADING: LazyLock<Regex> = LazyLock::new(|| {
    rx(&format!(
        r"^(?:mother|father|parent|guardian|caregiver|physician|doctor)(?:['’]s|s)?(?:\s+(?:details|information|info))?\s*:?$|^datos\s+{DE}\s+(?:\d+[a-z]{{0,2}}\s+)?{ROLES}[^:]*:?$"
    ))
});
/// A heading that opens the patient's own block (`Datos del paciente`, `Datos del menor`), folded.
static OUR_HEADING: LazyLock<Regex> = LazyLock::new(|| {
    rx(&format!(
        r"^patient(?:['’]s)?\s+(?:details|information|info)\s*:?$|^datos\s+(?:{DE}\s+)?(?:paciente|usuari[oa]|menor|personales)\b"
    ))
});
/// A line that starts with the patient label (`Paciente: ...`) opens the patient's block too, when that label
/// is the patient's (`Paciente (tutor):` is not), folded.
static PATIENT_LINE: LazyLock<Regex> =
    LazyLock::new(|| rx(r"^(?:paciente\b|patient(?:in|\(in\)|\(e\))(?:\s*:|$)|patient(?:(?:['’]s)?\s+name)?\s*:)"));

fn inline_patient_name(head: &str) -> bool {
    const NON_NAMES: &[&str] = &[
        "guardian",
        "mother",
        "father",
        "parent",
        "caregiver",
        "copy",
        "signature",
        "consent",
    ];
    let Some(name) = head.strip_prefix("patient ") else {
        return false;
    };
    let tokens = name_tokens(name);
    !head.contains(':') && tokens.len() >= 2 && !NON_NAMES.iter().any(|word| tokens.contains(*word))
}

/// A role word names someone else: in a birth label's note (`F. Nac. (tutor):`), at the start of a birth value
/// (`(tutor) 14/05/1979`) or before the colon of a label inside the line. `(edad)` is a note on the date.
static ROLE_WORD: LazyLock<Regex> = LazyLock::new(|| rx(&format!(r"\b{ROLES}")));
/// The rest of a line-start label with no colon, read as its value: it opens with `de` or a note and
/// reaches a colon (`Apellidos de quien firma (tutor): ...`). No whose-rule above parsed it, so it is
/// nobody's name or birth date.
static LABEL_TAIL: LazyLock<Regex> = LazyLock::new(|| rx(r"^(?:del?\b|\()[^:]*:"));
/// The words between a label inside the line and its colon, no digits in them (`del padre, madre o tutor:`).
static TO_COLON: LazyLock<Regex> = LazyLock::new(|| rx(r"^[^:\d]{1,60}:"));
/// The qualifiers of a name or birth label that still name the patient (`Nombre del usuario:`, `Nombre del menor:`).
const PATIENT_WORDS: [&str; 10] = [
    "paciente",
    "paciente/a",
    "la paciente",
    "usuario",
    "usuaria",
    "usuario/a",
    "menor",
    "pila",
    "patient",
    "patiente",
];
/// Neutral date/age qualifiers allowed inside a short note on a birth label (`(edad)`, `(dd/mm/aaaa)`).
const BIRTH_NOTE_WORDS: [&str; 10] = [
    "edad", "age", "alter", "anos", "fecha", "dd", "mm", "aaaa", "yyyy", "aa",
];

fn is_safe_birth_note(words: &[&str]) -> bool {
    words.is_empty()
        || PATIENT_WORDS.contains(&words.join(" ").as_str())
        || words.iter().all(|w| BIRTH_NOTE_WORDS.contains(w))
}

/// A folded line that opens with a label of its own (`Médico: ...`, `Visita 1: ...`), known to the table or
/// not: up to 40 characters with a letter before its first colon, unless they open a date (`14 sep 2026 10:30`).
fn labelish(f: &str) -> bool {
    let Some(k) = f.find(':') else {
        return false;
    };
    let head = f[..k].trim_start();
    let opens_date = |r: &Regex| r.find(head).is_some_and(|m| m.start() == 0);
    head.chars().count() <= 40
        && head.contains(|c: char| c.is_ascii_lowercase())
        && !opens_date(&DATE_NUM)
        && !opens_date(&DATE_WORD)
}

/// Lowercase, strip accents, normalise the ordinal sign: for matching only.
pub fn fold(s: &str) -> String {
    let s = s.replace(['º', '°'], "o").replace('ª', "a");
    let stripped: String = s.nfkd().filter(|c| canonical_combining_class(*c) == 0).collect();
    stripped.to_lowercase()
}

fn num(m: &regex::Captures<'_>, i: usize) -> Option<i64> {
    m.get(i).and_then(|g| g.as_str().parse().ok())
}

fn ymd(y: Option<i64>, m: Option<i64>, d: Option<i64>) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(
        i32::try_from(y?).ok()?,
        u32::try_from(m?).ok()?,
        u32::try_from(d?).ok()?,
    )
}

/// The order of day and month in a numeric date printed as `nn/nn/yyyy`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DateOrder {
    /// es, de, fr and UK English.
    #[default]
    DayFirst,
    /// US English.
    MonthFirst,
}

impl DateOrder {
    /// The order's name in the API and the stored flags: `day_first` or `month_first`.
    pub fn as_str(self) -> &'static str {
        match self {
            DateOrder::DayFirst => "day_first",
            DateOrder::MonthFirst => "month_first",
        }
    }

    /// The order named `day_first` or `month_first`; None for any other text.
    pub fn parse(s: &str) -> Option<DateOrder> {
        match s {
            "day_first" => Some(DateOrder::DayFirst),
            "month_first" => Some(DateOrder::MonthFirst),
            _ => None,
        }
    }
}

/// Regions whose short numeric date prints the month first (Unicode CLDR short date pattern
/// `M/d/y`: en-US and the US territories, en-PH, en-FM, en-MH, en-PW).
const MONTH_FIRST_COUNTRIES: [&str; 11] = ["US", "PR", "GU", "VI", "AS", "MP", "UM", "PH", "FM", "MH", "PW"];

/// The numeric date order a profile's country uses. None when the country prints both orders
/// (Canada), so its country does not settle the order.
pub fn country_date_order(country: &str) -> Option<DateOrder> {
    let c = country.trim().to_ascii_uppercase();
    if c == "CA" {
        None
    } else if MONTH_FIRST_COUNTRIES.contains(&c.as_str()) {
        Some(DateOrder::MonthFirst)
    } else {
        Some(DateOrder::DayFirst)
    }
}

/// A date read day first (see `parse_date_in`).
pub fn parse_date(s: &str) -> Option<NaiveDate> {
    parse_date_in(s, DateOrder::DayFirst)
}

/// True when `s` holds a date in either order.
pub fn reads_as_date(s: &str) -> bool {
    parse_date_in(s, DateOrder::DayFirst).is_some() || parse_date_in(s, DateOrder::MonthFirst).is_some()
}

/// True when the date in `s` is valid in both orders and they give different dates (`04/12/1985`).
pub fn order_matters(s: &str) -> bool {
    matches!(
        (parse_date_in(s, DateOrder::DayFirst), parse_date_in(s, DateOrder::MonthFirst)),
        (Some(a), Some(b)) if a != b
    )
}

/// OCR can join a month-name date to a clock or insert an underscore at the gap.
/// Only split a complete 4-digit year followed by a valid clock, never a serial number.
fn separate_clock(s: &str) -> Cow<'_, str> {
    static JOINED_CLOCK: LazyLock<Regex> =
        LazyLock::new(|| rx(r"^(\d{1,2}\.?\s+[\p{L}\p{M}]{3,10}\.?\s+\d{4})(?:_\s*)?((?:[01]\d|2[0-3]):[0-5]\d)\b"));
    JOINED_CLOCK.replace(s, "$1 $2")
}

/// The first date in `s`. A numeric `nn/nn/yyyy` date reads in `order`; ISO and month-name dates
/// read the same in both.
pub fn parse_date_in(s: &str, order: DateOrder) -> Option<NaiveDate> {
    let f = fold(s);
    if let Some(m) = DATE_NUM.captures(&f) {
        if m.get(4).is_some() {
            return ymd(num(&m, 4), num(&m, 5), num(&m, 6));
        }
        return match order {
            DateOrder::DayFirst => ymd(num(&m, 3), num(&m, 2), num(&m, 1)),
            DateOrder::MonthFirst => ymd(num(&m, 3), num(&m, 1), num(&m, 2)),
        };
    }
    if let Some(m) = DATE_WORD.captures(&f) {
        if m.get(1).is_some() {
            let mon = month(m.get(2)?.as_str())?;
            return ymd(num(&m, 3), Some(mon as i64), num(&m, 1));
        }
        let mon = month(m.get(4)?.as_str())?;
        return ymd(num(&m, 6), Some(mon as i64), num(&m, 5));
    }
    None
}

pub fn parse_datetime(s: &str) -> Option<NaiveDateTime> {
    datetime_with_clock(s).map(|(date, _)| date)
}

/// The importer stores a printed clock as UTC. A clock printed with another zone keeps its date but
/// not its clock, so the reading is matched and saved as date-only and needs review.
fn zone_not_utc(after_clock: &str) -> bool {
    ZONE.captures(after_clock).is_some_and(|m| {
        m.get(5).is_some()
            || (1..=4).any(|i| {
                m.get(i)
                    .is_some_and(|digits| digits.as_str().bytes().any(|b| b != b'0'))
            })
    })
}

/// The clock printed beside a collection or report date.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PrintedClock {
    /// Only a date.
    #[default]
    None,
    /// A clock that reads as UTC (00:00 included): kept as an exact instant.
    Utc,
    /// A clock that does not read as UTC (printed in another zone, or an hour no 12-hour clock
    /// prints): the date is kept, the clock is not.
    OtherZone,
}

/// What the numeric dates on the page prove about their order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PageDates {
    /// No numeric date has a part above 12.
    #[default]
    NoProof,
    /// A first part above 12 proves day first, a second part above 12 proves month first.
    Proves(DateOrder),
    /// Dates on the page prove both orders: the page mixes formats.
    Conflict,
}

/// A numeric date with a two-digit year (`11/03/26`), which no rule here expands.
static SHORT_YEAR_DATE: LazyLock<Regex> = LazyLock::new(|| rx(r"\b\d{1,2}[./-]\d{1,2}[./-]\d{2}\b"));

fn page_dates(folded: &str) -> PageDates {
    let (mut day, mut month) = (false, false);
    for m in DATE_NUM.captures_iter(folded) {
        if m.get(4).is_some() {
            continue;
        }
        // only a real calendar date in the order it proves counts: `14.0.2026` and `02/30/2026`
        // prove nothing
        if let (Some(a), Some(b)) = (num(&m, 1), num(&m, 2)) {
            day |= a > 12 && ymd(num(&m, 3), Some(b), Some(a)).is_some();
            month |= b > 12 && ymd(num(&m, 3), Some(a), Some(b)).is_some();
        }
    }
    match (day, month) {
        (false, false) => PageDates::NoProof,
        (true, false) => PageDates::Proves(DateOrder::DayFirst),
        (false, true) => PageDates::Proves(DateOrder::MonthFirst),
        (true, true) => PageDates::Conflict,
    }
}

/// The date with its printed clock (midnight when none), and what that clock is.
fn datetime_with_clock(s: &str) -> Option<(NaiveDateTime, PrintedClock)> {
    datetime_with_clock_in(s, DateOrder::DayFirst)
}

fn datetime_with_clock_in(s: &str, order: DateOrder) -> Option<(NaiveDateTime, PrintedClock)> {
    let separated = separate_clock(s);
    let d = parse_date_in(&separated, order)?;
    Some(match parse_clock(&separated) {
        Some((t, true)) => (d.and_time(t), PrintedClock::Utc),
        Some((t, false)) => (d.and_time(t), PrintedClock::OtherZone),
        None => (d.and_time(NaiveTime::MIN), PrintedClock::None),
    })
}

/// The clock time printed beside a date, 00:00 and seconds included, and whether it reads as UTC; None
/// when only a date is printed. The zone is read after the whole clock, seconds and `am`/`pm`
/// included. A 12-hour clock reads as its 24-hour time; an hour no 12-hour clock prints (`00:15 pm`,
/// `20:15 pm`) is not kept.
fn parse_clock(s: &str) -> Option<(NaiveTime, bool)> {
    let rest = DATE_NUM.replace_all(&fold(s), " ").into_owned();
    let m = TIME.captures(&rest)?;
    let seconds = m.get(3).map_or(Some(0), |_| num(&m, 3))?;
    let mut hour = u32::try_from(num(&m, 1)?).ok()?;
    let after = &rest[m.get(0)?.end()..];
    let mut kept = true;
    if let Some(meridiem) = m.get(4) {
        kept = (1..=12).contains(&hour);
        if kept {
            hour = hour % 12 + if meridiem.as_str() == "p" { 12 } else { 0 };
        }
    }
    let t = NaiveTime::from_hms_opt(hour, num(&m, 2)? as u32, seconds as u32)?;
    Some((t, kept && !zone_not_utc(after)))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Classification {
    pub doc_type: String,
    pub language: Option<String>,
    pub scores: BTreeMap<String, usize>,
    pub patient_name: Option<String>,
    pub birth_date: Option<NaiveDate>,
    pub sample_id: Option<String>,
    pub collected_at: Option<NaiveDateTime>,
    /// The clock printed with `collected_at`.
    pub collected_clock: PrintedClock,
    pub reported_at: Option<NaiveDateTime>,
    /// The clock printed with `reported_at`.
    pub reported_clock: PrintedClock,
    pub report_status: String,
    /// The printed birth, collection and report values, kept to read again in another date order.
    pub printed_dates: PrintedDates,
    /// What the page's own numeric dates prove about their order.
    pub page_dates: PageDates,
    /// A birth, collection or report value prints a two-digit year: it is not read, and the rows wait.
    pub short_year_date: bool,
    /// The order the dates above were read in.
    pub date_order: DateOrder,
    /// The order of a printed date that reads as two different dates is not shown (see
    /// `settle_date_order`), or the page mixes formats: the rows wait for a person.
    pub date_order_unclear: bool,
}

/// The raw values printed under the birth, collection and report labels.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrintedDates {
    pub birth: Option<String>,
    pub collected: Option<String>,
    pub reported: Option<String>,
}

impl Classification {
    /// Read the printed dates again in `order`.
    pub fn read_dates_in(&mut self, order: DateOrder) {
        self.date_order = order;
        self.birth_date = self
            .printed_dates
            .birth
            .as_deref()
            .and_then(|v| parse_date_in(v, order));
        let collected = self
            .printed_dates
            .collected
            .as_deref()
            .and_then(|v| datetime_with_clock_in(v, order));
        self.collected_at = collected.map(|(d, _)| d);
        self.collected_clock = collected.map_or(PrintedClock::None, |(_, c)| c);
        let reported = self
            .printed_dates
            .reported
            .as_deref()
            .and_then(|v| datetime_with_clock_in(v, order));
        self.reported_at = reported.map(|(d, _)| d);
        self.reported_clock = reported.map_or(PrintedClock::None, |(_, c)| c);
    }

    /// Settle the order of the page's numeric dates (`11/03/2026`: 3 November in the US, 11 March in
    /// Spain).
    /// - A page whose dates prove both orders mixes formats: the order is unclear, whatever the
    ///   profile says.
    /// - A page date with a part above 12 proves the order, and every date on the page reads in it:
    ///   a lab prints one format per report. A printed birth date that equals the profile's birth
    ///   date only in the other order contradicts the proof: the order is unclear. A date read in the
    ///   wrong order is left to the sanity checks of [`Classification::date_problems`].
    /// - With no proof on the page, the profile's birth date (when the printed one equals it in only
    ///   one order), then the profile's country, settle every date.
    /// - With none of these the dates read day first and any date that reads two ways is unclear.
    pub fn settle_date_order(&mut self, profile_birth: Option<NaiveDate>, country: Option<&str>) {
        let by_birth = || {
            let printed = self.printed_dates.birth.as_deref()?;
            let birth = profile_birth?;
            match (
                parse_date_in(printed, DateOrder::DayFirst) == Some(birth),
                parse_date_in(printed, DateOrder::MonthFirst) == Some(birth),
            ) {
                (true, false) => Some(DateOrder::DayFirst),
                (false, true) => Some(DateOrder::MonthFirst),
                _ => None,
            }
        };
        let two_ways = |v: &Option<String>| v.as_deref().is_some_and(order_matters);
        let p = &self.printed_dates;
        let (order, unclear) = match self.page_dates {
            PageDates::Conflict => (DateOrder::DayFirst, true),
            PageDates::Proves(o) => (o, two_ways(&p.birth) && by_birth().is_some_and(|b| b != o)),
            PageDates::NoProof => match by_birth().or_else(|| country.and_then(country_date_order)) {
                Some(o) => (o, false),
                None => (
                    DateOrder::DayFirst,
                    two_ways(&p.birth) || two_ways(&p.collected) || two_ways(&p.reported),
                ),
            },
        };
        self.read_dates_in(order);
        self.date_order_unclear = unclear;
    }

    /// What is wrong with the dates as read, for the import's dates check, as codes
    /// ([`date_problem_text`] says each in English): a collection after `now` (`date_future`) or a
    /// report on a later day (`report_future`), a collection before the profile's birth
    /// (`before_birth`) or after the report (`after_report`; by day when the report prints no clock), only a
    /// report date (`report_only`), no date at all (`date_missing`), a page that mixes day-first and month-first dates
    /// (`mixed_date_formats`), an order nothing settles (`date_order_unclear`), a two-digit year
    /// (`short_year_date`). A date read in the wrong order (`12/03/2026` beside a report on
    /// `11/14/2026`) usually fails one of them.
    pub fn date_problems(&self, profile_birth: Option<NaiveDate>, now: NaiveDateTime) -> Vec<&'static str> {
        let mut problems = Vec::new();
        if self.date_order_unclear && self.page_dates == PageDates::Conflict {
            // the page proves both orders, so no date read from it is evidence of anything else
            // (a missing, future or out-of-order date there only follows from the order forced)
            problems.push("mixed_date_formats");
            if self.short_year_date {
                problems.push("short_year_date");
            }
            return problems;
        }
        let when = self.collected_at.or(self.reported_at);
        if when.is_none() {
            problems.push("date_missing");
        }
        if when.is_some_and(|w| w > now) {
            problems.push("date_future");
        }
        if self.collected_at.is_some() && self.reported_at.is_some_and(|r| r.date() > now.date()) {
            problems.push("report_future");
        }
        if let (Some(b), Some(w)) = (profile_birth, when)
            && w.date() < b
        {
            problems.push("before_birth");
        }
        // a report date printed without a clock names a day and not its midnight (#656)
        let after = |collected: NaiveDateTime, reported: NaiveDateTime| match self.reported_clock {
            PrintedClock::None => collected.date() > reported.date(),
            PrintedClock::Utc | PrintedClock::OtherZone => collected > reported,
        };
        if let (Some(a), Some(b)) = (self.collected_at, self.reported_at)
            && after(a, b)
        {
            problems.push("after_report");
        }
        if self.collected_at.is_none() && self.reported_at.is_some() {
            problems.push("report_only");
        }
        if self.date_order_unclear {
            problems.push("date_order_unclear");
        }
        if self.short_year_date {
            problems.push("short_year_date");
        }
        problems
    }
}

/// The import's `dates` check detail when a two-digit year left no collection date.
pub const SHORT_YEAR_NO_DATE: &str = "a date prints a two-digit year, so no collection date was read";

/// Every code [`date_problem_text`] says in English, for the wording gate.
pub const DATE_PROBLEMS: [&str; 9] = [
    "date_missing",
    "date_future",
    "report_future",
    "before_birth",
    "after_report",
    "report_only",
    "mixed_date_formats",
    "date_order_unclear",
    "short_year_date",
];

/// A [`Classification::date_problems`] code in English, for the check's `detail`.
pub fn date_problem_text(code: &str) -> &'static str {
    match code {
        "date_missing" => "no collection date found",
        "date_future" => "collection date in the future",
        "report_future" => "report date in the future",
        "before_birth" => "collection date before birth",
        "after_report" => "collection date after report date",
        "report_only" => "only a report date was found",
        "mixed_date_formats" => "the page mixes day-first and month-first dates",
        "date_order_unclear" => "the page does not show whether its dates print the day or the month first",
        "short_year_date" => "a date prints a two-digit year",
        _ => "the dates need review",
    }
}

impl Default for Classification {
    fn default() -> Self {
        Classification {
            doc_type: "other".into(),
            language: None,
            scores: BTreeMap::new(),
            patient_name: None,
            birth_date: None,
            sample_id: None,
            collected_at: None,
            collected_clock: PrintedClock::None,
            reported_at: None,
            reported_clock: PrintedClock::None,
            report_status: "final".into(),
            printed_dates: PrintedDates::default(),
            page_dates: PageDates::NoProof,
            short_year_date: false,
            date_order: DateOrder::DayFirst,
            date_order_unclear: false,
        }
    }
}

/// Every label, longest first (Python's stable sort keeps the table order among equal lengths).
static ALL_LABELS: LazyLock<Vec<(&'static str, &'static str)>> = LazyLock::new(|| {
    let mut out: Vec<(&str, &str)> = LABELS
        .iter()
        .flat_map(|(k, labs)| labs.iter().map(move |l| (*k, *l)))
        .collect();
    out.sort_by_key(|(_, l)| std::cmp::Reverse(l.chars().count()));
    out
});

/// Character offset of a byte offset.
fn char_at(s: &str, byte: usize) -> usize {
    s[..byte].chars().count()
}

/// `Paciente: RIVERA, ALEX  F. nacimiento: 14/05/1979` -> {name: 'RIVERA, ALEX', birth: '14/05/1979'}.
/// The first non-empty value of each kind, in line order.
pub fn label_values(line: &str) -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = Vec::new();
    for (kind, value) in scan(line) {
        if !value.is_empty() && !out.iter().any(|(k, _)| *k == kind) {
            out.push((kind, value));
        }
    }
    out
}

/// The last word before the label, connectors skipped, is a staff word (`Médico del paciente:`,
/// `Médico   Nombre:`). After an earlier colon on the line the words are the previous label's value
/// (`Cobertura: ASISTENCIA MÉDICA Nombre:`, `Solicitante: ..., FACULTATIVO Nombre:`), so a staff word
/// there claims the next label only when a connector joins them (`Médico del paciente:`). A label that
/// names the patient by itself (`Paciente:`) is the doctor's only when joined by a connector too.
fn after_staff_word(before: &str, patient_label: bool) -> bool {
    let (own, in_value) = before.rfind(':').map_or((before, false), |k| (&before[k + 1..], true));
    let mut joined = false;
    for w in own.rsplit(|c: char| !c.is_ascii_lowercase()).filter(|w| !w.is_empty()) {
        if CONNECTORS.contains(&w) {
            joined = true;
            continue;
        }
        return STAFF.contains(&w) && (joined || (!in_value && !patient_label));
    }
    false
}

/// Every label on the line with its value, empty values included, in line order.
fn scan(line: &str) -> Vec<(&'static str, String)> {
    // In "Patient's Name:" the possessive would otherwise become the value of "Patient".
    // Start at the explicit Name label so the usual checks on its value still apply.
    static NAME_PREFIX: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)^\s*patient(?:['’]s)?\s+(name\s*:)"));
    let line = NAME_PREFIX
        .captures(line)
        .and_then(|m| m.get(1))
        .map_or(line, |label| &line[label.start()..]);
    let f = fold(line);
    // A section heading resets ownership but never supplies a name.
    if f.trim_start().starts_with("patient") && OUR_HEADING.is_match(f.trim()) {
        return Vec::new();
    }
    // (start, end) in characters of the folded line, as Python indexed it
    let mut hits: Vec<(usize, usize, &str, bool)> = Vec::new();
    let mut taken: Vec<(usize, usize)> = Vec::new();
    for (kind, lab) in ALL_LABELS.iter() {
        let mut from = 0usize;
        while let Some(rel) = f[from..].find(lab) {
            let i = from + rel;
            let j = i + lab.len();
            let (before, after) = crate::py::around(&f, i, j);
            if before.is_some_and(az) || after.is_some_and(az) {
                from = i + f[i..].chars().next().map_or(1, char::len_utf8);
                continue;
            }
            // \s*:? after the label
            let rest = &f[j..];
            let ws = rest.len() - rest.trim_start_matches(char::is_whitespace).len();
            let mut end = j + ws;
            let mut of_whom = false;
            if f[end..].starts_with(':') {
                end += 1;
            } else if WHOSE_KINDS.contains(kind)
                && let Some(m) = OF_WHOM.captures(&f[j..])
            {
                // `Nombre del titular:`, `F. Nac. de la madre:` name someone else and are never read;
                // `Apellidos del paciente:` is the patient's surname label
                end = j + m.get(0).map_or(0, |g| g.end());
                of_whom = m.get(1).is_some_and(|w| !PATIENT_WORDS.contains(&w.as_str()));
            } else if let Some(r) = f[end..].strip_prefix('(')
                && let Some(close) = r.find(')')
                && close <= 24
                && !r[..close].contains([':', '('])
            {
                // a short note between the label and its colon: `Fecha de nacimiento (edad): ...`. With no colon
                // after it the note stays in the value, where the value rules read it
                let after = &r[close + 1..];
                let ws2 = after.len() - after.trim_start_matches(char::is_whitespace).len();
                if after[ws2..].starts_with(':') {
                    end += 1 + close + 1 + ws2 + 1;
                    // on a name label it says whose name it is: `Nombre (del titular):` is someone else's; on a
                    // birth label only empty, a patient word, or a neutral date/age qualifier (`(edad)`, `(dd/mm/aaaa)`)
                    // is the patient's
                    let note = &r[..close];
                    let words: Vec<&str> = note
                        .split(|c: char| !c.is_ascii_lowercase())
                        .filter(|w| w.len() > 1 && !CONNECTORS.contains(w))
                        .collect();
                    of_whom = if NAME_KINDS.contains(kind) {
                        !words.is_empty() && !PATIENT_WORDS.contains(&words.join(" ").as_str())
                    } else {
                        *kind == "birth" && !is_safe_birth_note(&words)
                    };
                }
            }
            // a label inside the line with no colon after it is dropped below, unless words that name someone
            // else lead to its colon (`Nombre del padre, madre o tutor:`, `Nombre tutor:`): then it is their
            // label, and it ends the value before it
            if i != 0
                && WHOSE_KINDS.contains(kind)
                && !f[i..end].contains(':')
                && let Some(m) = TO_COLON.find(&f[end..])
                && ROLE_WORD.is_match(m.as_str())
            {
                end += m.end();
                of_whom = true;
            }
            from = end.max(i + 1);
            let (a, b) = (char_at(&f, i), char_at(&f, end));
            if taken.iter().any(|(x, y)| a < *y && *x < b) {
                continue;
            }
            // a label needs a colon after it, or must start the line, to count (avoids "Patient" in prose)
            let no_colon = !f[i..end].contains(':');
            if no_colon && a != 0 {
                continue;
            }
            // a line-start label with no colon whose words go on with a role names someone else
            // (`Apellidos del tutor RIVERA ORTEGA`)
            let role = no_colon && WHOSE_KINDS.contains(kind) && ROLE.is_match(&f[end..]);
            taken.push((a, b));
            // An inline family or staff member's birth date must not become
            // the patient's. A stand-alone English label starts the line.
            if *lab == "birth date"
                && (!matches!(f[..i].trim(), "" | "patient") || f[end..].trim_start().starts_with("of "))
            {
                of_whom = true;
            }
            // A staff label ends the preceding value but is not itself a patient name.
            let staff = NAME_KINDS.contains(kind) && after_staff_word(&f[..i], PATIENT_LABELS.contains(lab));
            let kind = if of_whom || role || staff { &"other" } else { kind };
            hits.push((a, b, kind, no_colon));
        }
    }
    hits.sort();
    let chars: Vec<char> = line.chars().collect();
    let mut out: Vec<(&'static str, String)> = Vec::new();
    for (i, (_a, b, kind, no_colon)) in hits.iter().enumerate() {
        let end = if i + 1 < hits.len() { hits[i + 1].0 } else { chars.len() };
        let (b, end) = ((*b).min(chars.len()), end.min(chars.len()));
        let value: String = if b < end {
            chars[b..end].iter().collect()
        } else {
            String::new()
        };
        let value = strip_chars(&value, " :|;,\t").to_string();
        // `Nombre del médico:` reads as the label `Nombre` with the value `del`: part of a longer label
        if !value.is_empty() && fold(&value).split_whitespace().all(|w| CONNECTORS.contains(&w)) {
            continue;
        }
        let mut kind: &'static str = LABELS.iter().find(|(k, _)| k == kind).map_or("name", |(k, _)| k);
        // the rest of a label read as its value, a name that opens with a note (`Nombre: (tutor) ...`) and a
        // birth date that opens with a role (`F. Nac.: (tutor) ...`) are nobody's name or birth date
        let fv = fold(&value);
        if (*no_colon && WHOSE_KINDS.contains(&kind) && LABEL_TAIL.is_match(&fv))
            || (NAME_KINDS.contains(&kind) && fv.starts_with('('))
            || (kind == "birth" && opens_with_role(&fv))
        {
            kind = "other";
        }
        out.push((kind, value));
    }
    out
}

/// A folded birth value that opens with a note naming someone else (`(tutor) 14/05/1979`,
/// `(firmante) 14/05/1979`); neutral date/age notes (`(edad)`) and patient words are kept.
fn opens_with_role(f: &str) -> bool {
    f.strip_prefix('(')
        .and_then(|r| r.find(')').map(|k| &r[..k]))
        .is_some_and(|note| {
            let words: Vec<&str> = note
                .split(|c: char| !c.is_ascii_lowercase())
                .filter(|w| w.len() > 1 && !CONNECTORS.contains(w))
                .collect();
            !is_safe_birth_note(&words)
        })
}

/// The value printed on the line after a label that stands alone at the end of its line: only a line
/// that holds no label itself, and only when it reads as that kind of value. A name of one word comes
/// back too; `classify` uses it only next to surnames read on the page. A block heading (`DATOS DEL TUTOR`) is
/// never a value.
fn next_line_value(kind: &str, next: &str) -> Option<String> {
    let v = strip_chars(next, " :|;,\t");
    let date_time = matches!(kind, "collected" | "reported");
    let f = if date_time { fold(&separate_clock(v)) } else { fold(v) };
    if v.is_empty() || !scan(next).is_empty() || labelish(&f) || OUR_HEADING.is_match(&f) || THEIR_HEADING.is_match(&f)
    {
        return None;
    }
    let ok = match kind {
        "name" | "surname" | "surname2" => {
            // a section heading, a place or a doctor under the label is not the patient's name, nor a
            // name with a staff word anywhere in it (`PEDRO SANZ GIL (Médico solicitante)`), nor one that
            // opens with a note (`(tutor) ALEX ...`)
            let mut words = f
                .split(|c: char| !c.is_ascii_lowercase())
                .filter(|w| !w.is_empty())
                .peekable();
            !f.starts_with('(')
                && !DIGIT.is_match(v)
                && !TYPE_WORDS
                    .iter()
                    .any(|(_, ws)| ws.iter().any(|w| has_bounded(&f, w, az)))
                && !INSTITUTION.iter().any(|w| has_bounded(&f, w, az))
                && words.peek().is_some()
                && words.all(|w| !STAFF.contains(&w))
        }
        // a two-digit year comes back too, so `classify` flags it instead of passing the page
        "birth" => (reads_as_date(v) || SHORT_YEAR_DATE.is_match(v)) && !opens_with_role(&f),
        "collected" | "reported" => reads_as_date(&f) || SHORT_YEAR_DATE.is_match(v),
        "sample" => v.split_whitespace().next().is_some_and(|t| DIGIT.is_match(t)),
        _ => false,
    };
    ok.then(|| v.to_string())
}

/// The page name: the given name, after the surnames printed under their own labels.
fn page_name(surnames: &[Option<String>; 2], given: Option<String>) -> Option<String> {
    let given = given?;
    let have = name_tokens(&given);
    let sur: Vec<&str> = surnames
        .iter()
        .flatten()
        .map(String::as_str)
        .filter(|s| !name_tokens(s).is_subset(&have))
        .collect();
    if sur.is_empty() {
        return Some(given);
    }
    Some(format!("{}, {given}", sur.join(" ")))
}

/// Guess type, language, patient block, dates and status from the first pages' text lines.
pub fn classify(lines: &[String]) -> Classification {
    classify_with_language_margin(lines).0
}

/// Also return the page language when it leads every other language by at least two words.
pub(crate) fn classify_with_language_margin(lines: &[String]) -> (Classification, Option<&'static str>) {
    let mut c = Classification::default();
    let folded: Vec<String> = lines.iter().map(|x| fold(x)).collect();
    let blob = folded.join("\n");
    let tokens: Vec<&str> = AZ_RUN.find_iter(&blob).map(|m| m.as_str()).collect();
    let lang_scores: Vec<(&str, usize)> = LANG_WORDS
        .iter()
        .map(|(lang, words)| (*lang, tokens.iter().filter(|t| words.contains(t)).count()))
        .collect();
    let mut clear_language = None;
    if lang_scores.iter().any(|(_, n)| *n > 0) {
        // Python's max keeps the first of equal scores
        let mut best = lang_scores[0];
        for s in &lang_scores[1..] {
            if s.1 > best.1 {
                best = *s;
            }
        }
        c.language = Some(best.0.to_string());
        if lang_scores
            .iter()
            .all(|(lang, score)| *lang == best.0 || best.1 >= *score + 2)
        {
            clear_language = Some(best.0);
        }
    }
    let mut best: Option<(&str, usize)> = None;
    for (t, words) in TYPE_WORDS.iter() {
        let n: usize = words.iter().map(|w| count_bounded(&blob, w, az)).sum();
        c.scores.insert(t.to_string(), n);
        if best.is_none_or(|(_, b)| n > b) {
            best = Some((t, n));
        }
    }
    if let Some((t, n)) = best
        && n > 0
    {
        c.doc_type = t.to_string();
    }
    let mut given: Option<String> = None;
    // one word under a lone name label: the given name only when surnames are on the page too
    let mut given_one_word: Option<String> = None;
    let mut surnames: [Option<String>; 2] = [None, None];
    // under a heading for someone else (`DATOS DEL TUTOR`) the names and birth date are theirs, up to the
    // patient's own heading or `Paciente` line
    let mut other_heading: Option<&str> = None;
    for (n, line) in lines.iter().enumerate() {
        let head = folded[n].trim();
        // A guardian's form can say "Patient copy" above the guardian's own details.
        // Only restore the inline, colonless layout after a clinician heading.
        let clinician = other_heading.is_some_and(|h| h.starts_with("doctor") || h.starts_with("physician"));
        let bare_patient = head == "patient" || (clinician && inline_patient_name(head));
        let ours = OUR_HEADING.is_match(head)
            || ((PATIENT_LINE.is_match(head) || bare_patient) && scan(line).first().is_some_and(|(k, _)| *k == "name"));
        if ours {
            other_heading = None;
        } else if THEIR_HEADING.is_match(head) {
            other_heading = Some(head);
        }
        let theirs = other_heading.is_some();
        let mut found = label_values(line);
        found.retain(|(k, _)| !(theirs && WHOSE_KINDS.contains(k)));
        // `Nombre:` alone at the end of its line, the value on the next one
        if let Some((kind, v)) = scan(line).last()
            && v.is_empty()
            && !(theirs && WHOSE_KINDS.contains(kind))
            && !found.iter().any(|(k, _)| k == kind)
            && let Some(v) = lines.get(n + 1).and_then(|next| next_line_value(kind, next))
        {
            match (*kind, name_tokens(&v).len()) {
                ("name", 0) => {}
                ("name", 1) => given_one_word = given_one_word.or(Some(v)),
                _ => found.push((kind, v)),
            }
        }
        for (kind, value) in found {
            let name_like = TWO_LETTERS.is_match(&value);
            match kind {
                "name" if given.is_none() && name_like => given = Some(value),
                "surname" if surnames[0].is_none() && name_like => surnames[0] = Some(value),
                "surname2" if surnames[1].is_none() && name_like => surnames[1] = Some(value),
                "birth" if c.printed_dates.birth.is_none() && reads_as_date(&value) => {
                    c.printed_dates.birth = Some(value)
                }
                "sample" if c.sample_id.is_none() => {
                    let tok = value.split_whitespace().next().unwrap_or("");
                    if DIGIT.is_match(tok) {
                        c.sample_id = Some(tok.to_string());
                    }
                }
                "collected" if c.printed_dates.collected.is_none() && reads_as_date(&separate_clock(&value)) => {
                    c.printed_dates.collected = Some(value)
                }
                "reported" if c.printed_dates.reported.is_none() && reads_as_date(&separate_clock(&value)) => {
                    c.printed_dates.reported = Some(value)
                }
                "birth" | "collected" | "reported" if !reads_as_date(&value) && SHORT_YEAR_DATE.is_match(&value) => {
                    c.short_year_date = true
                }
                _ => {}
            }
        }
    }
    if given.is_none() && surnames.iter().any(Option::is_some) {
        given = given_one_word;
    }
    c.patient_name = page_name(&surnames, given);
    c.page_dates = page_dates(&blob);
    c.read_dates_in(match c.page_dates {
        PageDates::Proves(o) => o,
        PageDates::NoProof | PageDates::Conflict => DateOrder::DayFirst,
    });
    for (status, words) in STATUS.iter() {
        if words
            .iter()
            .any(|w| crate::py::occurrences(&blob, w).any(|i| !crate::py::around(&blob, i, i).0.is_some_and(az)))
        {
            c.report_status = status.to_string();
            break;
        }
    }
    (c, clear_language)
}

// ------------------------------------------------------------------ identity ----

pub fn name_tokens(name: &str) -> BTreeSet<String> {
    AZ_RUN
        .find_iter(&fold(name))
        .map(|m| m.as_str())
        .filter(|t| t.len() > 1)
        .map(String::from)
        .collect()
}

/// matched | mismatch | missing | hinted (name or birth date alone matched, the other absent).
pub fn identity_match(
    page_name: Option<&str>,
    page_birth: Option<NaiveDate>,
    profile_name: &str,
    profile_birth: Option<NaiveDate>,
) -> &'static str {
    let page_name = page_name.filter(|n| !n.is_empty());
    if page_name.is_none() && page_birth.is_none() {
        return "missing";
    }
    let name_ok = page_name.map(|n| {
        let (got, want) = (name_tokens(n), name_tokens(profile_name));
        !want.is_empty() && want.is_subset(&got)
    });
    let birth_ok = match (page_birth, profile_birth) {
        (Some(a), Some(b)) => Some(a == b),
        _ => None,
    };
    if name_ok == Some(false) || birth_ok == Some(false) {
        return "mismatch";
    }
    if name_ok == Some(true) && birth_ok == Some(true) {
        return "matched";
    }
    "hinted"
}

/// Another profile in the same household, checked against the page text as a safety net.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HouseholdMember<'a> {
    pub display_name: &'a str,
    pub birth_date: Option<NaiveDate>,
}

/// Every date on the folded page in any format `parse_date_in` reads, a numeric date in both orders.
fn all_dates(folded: &str) -> BTreeSet<NaiveDate> {
    let mut out = BTreeSet::new();
    for m in DATE_NUM.captures_iter(folded) {
        if m.get(4).is_some() {
            out.extend(ymd(num(&m, 4), num(&m, 5), num(&m, 6)));
        } else {
            // both orders: a member's `09/25/2008` on a month-first page must still count, and an
            // extra reading can only hold a page for a person, never pass it
            out.extend(ymd(num(&m, 3), num(&m, 2), num(&m, 1)));
            out.extend(ymd(num(&m, 3), num(&m, 1), num(&m, 2)));
        }
    }
    for m in DATE_WORD.captures_iter(folded) {
        let d = if m.get(1).is_some() {
            month(m.get(2).map_or("", |g| g.as_str())).and_then(|mon| ymd(num(&m, 3), Some(mon as i64), num(&m, 1)))
        } else {
            month(m.get(4).map_or("", |g| g.as_str())).and_then(|mon| ymd(num(&m, 6), Some(mon as i64), num(&m, 5)))
        };
        if let Some(d) = d {
            out.insert(d);
        }
    }
    out
}

/// True when any OTHER household member's distinguishing full name (accent- and case-insensitive,
/// any word order, excluding names whose tokens are a subset of the target profile's own name) or
/// distinguishing birth date (differing from the target profile's birth date, in any date format
/// `parse_date` reads) appears anywhere on the page.
pub fn other_member_on_page(
    lines: &[String],
    profile_name: &str,
    profile_birth: Option<NaiveDate>,
    others: &[HouseholdMember<'_>],
) -> bool {
    if others.is_empty() {
        return false;
    }
    let blob = lines.iter().map(|l| fold(l)).collect::<Vec<_>>().join("\n");
    let tokens: BTreeSet<String> = AZ_RUN
        .find_iter(&blob)
        .map(|m| m.as_str())
        .filter(|t| t.len() > 1)
        .map(String::from)
        .collect();
    let own_tokens = name_tokens(profile_name);
    let dates = all_dates(&blob);
    others.iter().any(|other| {
        let want = name_tokens(other.display_name);
        let name_here = !want.is_empty() && !want.is_subset(&own_tokens) && want.is_subset(&tokens);
        let birth_here = other
            .birth_date
            .is_some_and(|d| Some(d) != profile_birth && dates.contains(&d));
        name_here || birth_here
    })
}

/// Page-level identity match with the household safety net: never auto-matches (`matched`)
/// when another household member also appears on the page (downgraded to `hinted` so the
/// person confirms in the UI).
pub fn identity_match_in_household(
    lines: &[String],
    page_name: Option<&str>,
    page_birth: Option<NaiveDate>,
    profile_name: &str,
    profile_birth: Option<NaiveDate>,
    others: &[HouseholdMember<'_>],
) -> &'static str {
    let m = identity_match(page_name, page_birth, profile_name, profile_birth);
    if m == "matched" && other_member_on_page(lines, profile_name, profile_birth, others) {
        "hinted"
    } else {
        m
    }
}

/// `has_bounded` with the `[a-z0-9]` neighbour rule the templates use.
pub fn has_word(folded: &str, word: &str) -> bool {
    has_bounded(folded, &fold(word), crate::py::az09)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).expect("date")
    }

    #[test]
    fn test_parse_date() {
        for (s, want) in [
            ("14/05/1979", Some(d(1979, 5, 14))),
            ("14.05.1979", Some(d(1979, 5, 14))),
            ("1979-05-14", Some(d(1979, 5, 14))),
            ("14 May 1979", Some(d(1979, 5, 14))),
            ("May 14, 1979", Some(d(1979, 5, 14))),
            ("3 de marzo", None),
            ("31/02/2026", None),
        ] {
            assert_eq!(parse_date(s), want, "{s}");
        }
    }

    #[test]
    fn test_parse_datetime_keeps_the_time() {
        assert_eq!(
            parse_datetime("14/09/2026 08:15"),
            Some(d(2026, 9, 14).and_hms_opt(8, 15, 0).expect("time"))
        );
    }

    fn us_report(collected: &str, birth: &str) -> Vec<String> {
        [
            "Clinical Laboratory Results".to_string(),
            format!("Patient: RIVERA, ALEX      DOB: {birth}"),
            format!("Collected: {collected} 08:15      Specimen ID: AB-1"),
            "Test Result Units Reference Range".to_string(),
        ]
        .to_vec()
    }

    #[test]
    fn test_a_date_reads_in_either_order() {
        assert_eq!(
            parse_date_in("11/25/2026", DateOrder::MonthFirst),
            Some(d(2026, 11, 25))
        );
        assert_eq!(parse_date_in("11/25/2026", DateOrder::DayFirst), None);
        assert_eq!(parse_date_in("2026-11-03", DateOrder::MonthFirst), Some(d(2026, 11, 3)));
        assert!(reads_as_date("11/25/2026") && reads_as_date("25/11/2026"));
        assert!(order_matters("04/12/1985"));
        assert!(!order_matters("11/25/2026") && !order_matters("05/05/2026") && !order_matters("2026-11-03"));
        assert_eq!(country_date_order("us"), Some(DateOrder::MonthFirst));
        assert_eq!(country_date_order("ES"), Some(DateOrder::DayFirst));
        assert_eq!(country_date_order("CA"), None);
    }

    fn report_with(lines: &[&str]) -> Vec<String> {
        let mut out = vec![
            "Clinical Laboratory Results".to_string(),
            "Patient: RIVERA, ALEX".to_string(),
        ];
        out.extend(lines.iter().map(|l| l.to_string()));
        out.push("Test Result Units Reference Range".to_string());
        out
    }

    /// #438: a page date with a part above 12 proves the order, whatever the profile's country. A
    /// printed birth date that reads two ways is shown only by the profile's own birth date.
    #[test]
    fn test_a_page_date_above_twelve_settles_the_order() {
        let mut c = classify(&us_report("11/25/2026", "04/12/1985"));
        assert_eq!(c.page_dates, PageDates::Proves(DateOrder::MonthFirst));
        c.settle_date_order(Some(d(1985, 4, 12)), Some("ES"));
        assert_eq!(
            c.collected_at,
            Some(d(2026, 11, 25).and_hms_opt(8, 15, 0).expect("time"))
        );
        assert_eq!(c.birth_date, Some(d(1985, 4, 12)));
        assert!(!c.date_order_unclear);
        // with no profile birth date the printed one reads in the proven order too
        c.settle_date_order(None, Some("ES"));
        assert_eq!(c.birth_date, Some(d(1985, 4, 12)));
        assert!(!c.date_order_unclear);
        // it equals the profile's birth date only in the other order: the page mixes formats
        c.settle_date_order(Some(d(1985, 12, 4)), Some("US"));
        assert!(c.date_order_unclear);

        let mut c = classify(&us_report("25/11/2026", "1985-04-12"));
        assert_eq!(c.page_dates, PageDates::Proves(DateOrder::DayFirst));
        c.settle_date_order(None, Some("US"));
        assert_eq!(c.collected_at.map(|t| t.date()), Some(d(2026, 11, 25)));
        assert_eq!(c.birth_date, Some(d(1985, 4, 12)));
        assert!(!c.date_order_unclear);
    }

    /// #438: with every part 12 or less, the profile's own birth date settles the order, then its
    /// country; with neither the dates are held as unclear.
    #[test]
    fn test_an_ambiguous_page_reads_by_birth_date_then_country_else_unclear() {
        let lines = us_report("11/03/2026", "04/12/1985");
        let mut c = classify(&lines);
        assert_eq!(c.page_dates, PageDates::NoProof);

        c.settle_date_order(Some(d(1985, 4, 12)), Some("ES"));
        assert_eq!(c.date_order, DateOrder::MonthFirst);
        assert_eq!(c.collected_at.map(|t| t.date()), Some(d(2026, 11, 3)));
        assert_eq!(c.birth_date, Some(d(1985, 4, 12)));
        assert!(!c.date_order_unclear);

        c.settle_date_order(Some(d(1985, 12, 4)), Some("US"));
        assert_eq!(c.date_order, DateOrder::DayFirst);
        assert_eq!(c.collected_at.map(|t| t.date()), Some(d(2026, 3, 11)));
        assert!(!c.date_order_unclear);

        c.settle_date_order(None, Some("US"));
        assert_eq!(c.collected_at.map(|t| t.date()), Some(d(2026, 11, 3)));
        c.settle_date_order(Some(d(1990, 1, 1)), Some("ES"));
        assert_eq!(c.collected_at.map(|t| t.date()), Some(d(2026, 3, 11)));
        assert!(!c.date_order_unclear);

        c.settle_date_order(None, None);
        assert!(c.date_order_unclear);
        c.settle_date_order(Some(d(1990, 1, 1)), Some("CA"));
        assert!(c.date_order_unclear);

        // a date that reads the same either way leaves nothing unclear
        let mut same = classify(&us_report("05/05/2026", "1985-04-12"));
        same.settle_date_order(None, None);
        assert!(!same.date_order_unclear);
        assert_eq!(same.collected_at.map(|t| t.date()), Some(d(2026, 5, 5)));
    }

    /// #438: a page whose dates prove both orders mixes formats. Neither the profile's birth date
    /// nor its country may pick one.
    #[test]
    fn test_a_page_that_proves_both_orders_is_unclear_whatever_the_profile() {
        let mut c = classify(&report_with(&[
            "DOB: 04/12/1985",
            "Collected: 11/25/2026 08:15",
            "Reported: 26/11/2026",
        ]));
        assert_eq!(c.page_dates, PageDates::Conflict);
        c.settle_date_order(Some(d(1985, 4, 12)), Some("US"));
        assert!(c.date_order_unclear);
        c.settle_date_order(Some(d(1985, 12, 4)), Some("ES"));
        assert!(c.date_order_unclear);
    }

    /// #438: a lab prints one format per report, so a date with a part above 12 settles the order
    /// of every date on the page, those that read two ways included.
    #[test]
    fn test_a_proven_order_reads_every_date_on_the_page() {
        let mut c = classify(&report_with(&[
            "DOB: 1985-04-25",
            "Collected: 11/03/2026 08:15",
            "Reported: 12/14/2026",
        ]));
        assert_eq!(c.page_dates, PageDates::Proves(DateOrder::MonthFirst));
        c.settle_date_order(Some(d(1985, 4, 25)), None);
        assert!(!c.date_order_unclear);
        assert_eq!(c.collected_at.map(|t| t.date()), Some(d(2026, 11, 3)));
        assert_eq!(c.reported_at.map(|t| t.date()), Some(d(2026, 12, 14)));
        let now = d(2026, 12, 20).and_hms_opt(9, 0, 0).expect("time");
        assert_eq!(c.date_problems(Some(d(1985, 4, 25)), now), Vec::<&str>::new());
    }

    /// #438: a date that the proven order reads wrongly is caught by the sanity checks: a
    /// collection on 12/03/2026 beside a report on 11/14/2026 reads as 3 December, after the report.
    #[test]
    fn test_the_sanity_checks_catch_a_date_read_in_the_wrong_order() {
        let mut c = classify(&report_with(&["Collected: 12/03/2026 08:15", "Reported: 11/14/2026"]));
        c.settle_date_order(None, None);
        assert!(!c.date_order_unclear);
        let now = d(2026, 12, 20).and_hms_opt(9, 0, 0).expect("time");
        assert_eq!(c.date_problems(None, now), vec!["after_report"]);
        // read on 20 November, the same page also has its collection in the future
        let early = d(2026, 11, 20).and_hms_opt(9, 0, 0).expect("time");
        assert!(c.date_problems(None, early).contains(&"date_future"));
        // a report on a later day than the import, and a collection before the birth date
        let mut c = classify(&report_with(&["Collected: 11/03/2026 08:15", "Reported: 12/24/2026"]));
        c.settle_date_order(None, None);
        assert_eq!(
            c.date_problems(Some(d(2026, 11, 4)), now),
            vec!["report_future", "before_birth"]
        );
    }

    /// #656: a report date without a clock names a day, so a sample of that day is not after it. A report of the day
    /// before is, and a report that prints a clock is compared by its time, 00:00 included.
    #[test]
    fn test_a_report_without_a_clock_is_compared_by_its_day() {
        let now = d(2026, 12, 20).and_hms_opt(9, 0, 0).expect("time");
        for (collected, reported, after) in [
            ("2025-05-20 10:00", "2025-05-20", false),
            ("2025-05-20", "2025-05-20", false),
            ("2025-05-20 10:00", "2025-05-21", false),
            ("2025-05-20 10:00", "2025-05-19", true),
            ("2025-05-20", "2025-05-19", true),
            ("2025-05-20 10:00", "2025-05-20 12:00", false),
            ("2025-05-20 10:00", "2025-05-20 09:00", true),
            ("2025-05-20 10:00", "2025-05-20 00:00", true),
        ] {
            let mut c = classify(&report_with(&[
                &format!("Collected: {collected}"),
                &format!("Reported: {reported}"),
            ]));
            c.settle_date_order(None, None);
            let problems: &[&str] = if after { &["after_report"] } else { &[] };
            assert_eq!(c.date_problems(None, now), problems, "{collected}, reported {reported}");
        }
    }

    /// #438: a two-digit year is never expanded by a guessed century: it is flagged, and no date is
    /// read from it.
    #[test]
    fn test_a_two_digit_year_is_flagged_not_read() {
        let mut c = classify(&report_with(&["DOB: 04/12/85", "Collected: 11/03/26 08:15"]));
        assert!(c.short_year_date);
        assert_eq!((c.birth_date, c.collected_at), (None, None));
        c.settle_date_order(Some(d(1985, 4, 12)), Some("US"));
        assert_eq!((c.birth_date, c.collected_at), (None, None));
        assert!(!classify(&report_with(&["Collected: 11/03/2026 08:15"])).short_year_date);
    }

    /// #453: the dates check names its problems as codes.
    #[test]
    fn test_date_problems_are_codes() {
        let now = d(2026, 12, 20).and_hms_opt(9, 0, 0).expect("time");
        let mut c = classify(&us_report("11/03/2026", "1985-04-12"));
        c.settle_date_order(None, None);
        assert_eq!(c.date_problems(None, now), vec!["date_order_unclear"]);
        c.settle_date_order(None, Some("US"));
        assert!(c.date_problems(None, now).is_empty());

        let mut mixed = classify(&report_with(&["Collected: 11/25/2026 08:15", "Reported: 26/11/2026"]));
        mixed.settle_date_order(None, Some("US"));
        assert_eq!(mixed.date_problems(None, now), vec!["mixed_date_formats"]);
        assert_eq!(
            date_problem_text("mixed_date_formats"),
            "the page mixes day-first and month-first dates"
        );
        let none = classify(&report_with(&["Nothing dated here"]));
        assert_eq!(none.date_problems(None, now), vec!["date_missing"]);
    }

    /// #438: only a real calendar date proves an order. A zero part (`14.0.2026`) or an impossible
    /// date (`02/30/2026`) leaves the page unproven, so a US profile still reads `11/03/2026` as
    /// 3 November.
    #[test]
    fn test_only_a_real_date_proves_the_order() {
        for footer in [
            "Printed 14.0.2026",
            "Printed 0.14.2026",
            "Printed 30/02/2026",
            "Printed 02/30/2026",
        ] {
            let mut c = classify(&report_with(&[
                "DOB: 1985-04-12",
                "Collected: 11/03/2026 08:15",
                footer,
            ]));
            assert_eq!(c.page_dates, PageDates::NoProof, "{footer}");
            c.settle_date_order(Some(d(1985, 4, 12)), Some("US"));
            assert_eq!(c.collected_at.map(|t| t.date()), Some(d(2026, 11, 3)), "{footer}");
        }
        let c = classify(&report_with(&["Collected: 11/03/2026 08:15", "Printed 13/02/2026"]));
        assert_eq!(c.page_dates, PageDates::Proves(DateOrder::DayFirst));
    }

    /// #438: a two-digit year printed on the line after its label is flagged too, not dropped.
    #[test]
    fn test_a_two_digit_year_on_the_next_line_is_flagged() {
        for lines in [
            vec!["Collected: 2026-11-02 08:15", "Reported:", "11/03/26"],
            vec!["Collected:", "11/03/26 08:15"],
            vec!["DOB:", "04/12/85", "Collected: 2026-11-02 08:15"],
        ] {
            let c = classify(&report_with(&lines));
            assert!(c.short_year_date, "{lines:?}");
            let now = d(2026, 12, 20).and_hms_opt(9, 0, 0).expect("time");
            assert!(c.date_problems(None, now).contains(&"short_year_date"), "{lines:?}");
        }
    }

    /// #438: the household safety net reads a numeric date in both orders, so another member's
    /// month-first birth date on the page still holds it for a person.
    #[test]
    fn test_a_household_member_birth_date_counts_in_either_order() {
        let lines = report_with(&["DOB: 05/14/1979", "Collected: 11/25/2026 08:15", "Also: 09/25/2008"]);
        let other = [HouseholdMember {
            display_name: "Jamie Doe",
            birth_date: Some(d(2008, 9, 25)),
        }];
        assert!(other_member_on_page(
            &lines,
            "Alex Rivera",
            Some(d(1979, 5, 14)),
            &other
        ));
    }

    #[test]
    fn test_patient_block_dates_and_language_es() {
        let lines: Vec<String> = [
            "LabNorte",
            "Informe de resultados de laboratorio",
            "Paciente: RIVERA, ALEX      F. nacimiento: 14/05/1979",
            "Fecha de toma: 14/09/2026 08:15      Nº muestra: LN-1",
            "Fecha de informe: 14/09/2026 13:40      Página 1/3",
            "Prueba Resultado Unidades Valores de referencia",
            "HEMOGRAMA",
        ]
        .map(String::from)
        .to_vec();
        let c = classify(&lines);
        assert_eq!(
            (c.doc_type.as_str(), c.language.as_deref(), c.report_status.as_str()),
            ("lab_report", Some("es"), "final")
        );
        assert_eq!(c.patient_name.as_deref(), Some("RIVERA, ALEX"));
        assert_eq!(c.birth_date, Some(d(1979, 5, 14)));
        assert_eq!(c.collected_at, d(2026, 9, 14).and_hms_opt(8, 15, 0));
        assert_eq!(c.collected_clock, PrintedClock::Utc);
        assert_eq!(c.reported_at, d(2026, 9, 14).and_hms_opt(13, 40, 0));
        assert_eq!(c.sample_id.as_deref(), Some("LN-1"));
    }

    #[test]
    fn test_collection_clock_reads_seconds_before_the_zone() {
        let collected = |when: &str| {
            let c = classify(&[
                "LabNorte".into(),
                "Informe de resultados de laboratorio".into(),
                format!("Fecha de toma: {when}"),
            ]);
            (c.collected_at, c.collected_clock)
        };
        let day = d(2026, 9, 14);
        assert_eq!(
            collected("14/09/2026 08:15:30 +02:00"),
            (day.and_hms_opt(8, 15, 30), PrintedClock::OtherZone)
        );
        assert_eq!(
            collected("14/09/2026 08:15:30"),
            (day.and_hms_opt(8, 15, 30), PrintedClock::Utc)
        );
        assert_eq!(
            collected("14/09/2026 00:00 +02:00"),
            (day.and_hms_opt(0, 0, 0), PrintedClock::OtherZone)
        );
        assert_eq!(collected("14/09/2026"), (day.and_hms_opt(0, 0, 0), PrintedClock::None));
    }

    #[test]
    fn test_collection_clock_reads_am_and_pm_before_the_zone() {
        let collected = |when: &str| {
            let c = classify(&[
                "LabNorte".into(),
                "Informe de resultados de laboratorio".into(),
                format!("Fecha de toma: {when}"),
            ]);
            (c.collected_at, c.collected_clock)
        };
        let day = d(2026, 9, 14);
        for (when, clock) in [
            ("14/09/2026 08:15 PM", (20, 15)),
            ("14/09/2026 8:15 p. m.", (20, 15)),
            ("14/09/2026 08:15 am", (8, 15)),
            ("14/09/2026 08:15PM", (20, 15)),
            ("14/09/2026 8:15p.m.", (20, 15)),
            ("14/09/2026 12:05 AM", (0, 5)),
            ("14/09/2026 12:05 p.m.", (12, 5)),
            ("14/09/2026 08:15", (8, 15)),
            ("14/09/2026 00:00", (0, 0)),
        ] {
            assert_eq!(
                collected(when),
                (day.and_hms_opt(clock.0, clock.1, 0), PrintedClock::Utc),
                "{when}"
            );
        }
        // An attached `PM` is part of the clock, so the zone after it is still read, never its digits.
        for when in ["14/09/2026 08:15 PM +02:00", "14/09/2026 08:15PM +02:00"] {
            assert_eq!(
                collected(when),
                (day.and_hms_opt(20, 15, 0), PrintedClock::OtherZone),
                "{when}"
            );
        }
        // No 12-hour clock prints these: the date stays and the clock is not kept.
        for when in ["14/09/2026 20:15 PM", "14/09/2026 00:15 am"] {
            assert_eq!(collected(when).1, PrintedClock::OtherZone, "{when}");
        }
    }

    #[test]
    fn test_report_status() {
        for (line, status) in [
            ("Laborbefund - Vorläufiger Befund", "preliminary"),
            ("Laborbefund - KORRIGIERTER BEFUND", "amended"),
            ("Informe de resultados - INFORME RECTIFICADO", "amended"),
            ("Compte rendu provisoire", "preliminary"),
            ("Laboratory report", "final"),
        ] {
            assert_eq!(
                classify(&[line.into(), "Patient: X".into()]).report_status,
                status,
                "{line}"
            );
        }
    }

    #[test]
    fn test_non_lab_types() {
        let c = |l: &[&str]| classify(&l.iter().map(|s| s.to_string()).collect::<Vec<_>>()).doc_type;
        assert_eq!(
            c(&["Informe de alta hospitalaria", "Fecha de ingreso: 01/02/2026"]),
            "discharge"
        );
        assert_eq!(
            c(&[
                "Radiology report",
                "Findings: no acute change",
                "Impression: normal MRI"
            ]),
            "imaging_report"
        );
        assert_eq!(c(&["Hola", "nada que ver"]), "other");
    }

    #[test]
    fn test_identity_match() {
        let born = Some(d(2017, 6, 21));
        assert_eq!(
            identity_match(Some("RIVERA, LUCÍA"), born, "Lucía Rivera", born),
            "matched"
        );
        assert_eq!(
            identity_match(Some("Lucia Rivera"), born, "Lucía Rivera", born),
            "matched"
        );
        assert_eq!(
            identity_match(Some("RIVERA, ALEX"), Some(d(1979, 5, 14)), "Lucía Rivera", born),
            "mismatch"
        );
        assert_eq!(
            identity_match(Some("RIVERA, LUCIA"), Some(d(2017, 6, 22)), "Lucía Rivera", born),
            "mismatch"
        );
        assert_eq!(
            identity_match(Some("RIVERA, LUCIA"), None, "Lucía Rivera", born),
            "hinted"
        );
        assert_eq!(identity_match(None, None, "Lucía Rivera", born), "missing");
    }

    fn page(lines: &[&str]) -> Classification {
        classify(&lines.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    /// The patient block of a Spanish page against a two-surname profile born 1979-05-14.
    fn against_full_name(lines: &[&str]) -> &'static str {
        let c = page(lines);
        identity_match(
            c.patient_name.as_deref(),
            c.birth_date,
            "Alex Rivera Ortega",
            Some(d(1979, 5, 14)),
        )
    }

    /// The page against the child's profile: Lucía Sanz Rivera, born 2015-02-01.
    fn against_child(lines: &[&str]) -> &'static str {
        let c = page(lines);
        identity_match(
            c.patient_name.as_deref(),
            c.birth_date,
            "Lucía Sanz Rivera",
            Some(d(2015, 2, 1)),
        )
    }

    #[test]
    fn surnames_and_given_name_combine_into_one_page_name() {
        // Spanish public health lab: one line, or one label per line
        for lines in [
            &["Apellidos: RIVERA ORTEGA      Nombre: ALEX"][..],
            &["Apellidos: RIVERA ORTEGA", "Nombre: ALEX"],
            &["Nombre: ALEX", "Apellidos: RIVERA ORTEGA"],
            &["Primer apellido: RIVERA   Segundo apellido: ORTEGA   Nombre: ALEX"],
        ] {
            let c = page(lines);
            assert_eq!(
                c.patient_name.as_deref().map(name_tokens),
                Some(name_tokens("Alex Rivera Ortega")),
                "{lines:?}"
            );
        }
        assert_eq!(
            page(&["Apellidos: RIVERA ORTEGA      Nombre: ALEX"])
                .patient_name
                .as_deref(),
            Some("RIVERA ORTEGA, ALEX")
        );
        // a combined label is one name, not a surname plus a connector
        for line in [
            "Apellidos y nombre: RIVERA ORTEGA, ALEX",
            "Nombre y apellidos: ALEX RIVERA ORTEGA",
        ] {
            assert_eq!(
                page(&[line]).patient_name.as_deref().map(name_tokens),
                Some(name_tokens("Alex Rivera Ortega")),
                "{line}"
            );
        }
        // the surnames alone are no page name
        assert_eq!(page(&["Apellidos: RIVERA ORTEGA"]).patient_name, None);
    }

    #[test]
    fn spanish_layouts_match_the_full_name_profile() {
        for lines in [
            &[
                "Apellidos: RIVERA ORTEGA      Nombre: ALEX",
                "Fecha de nacimiento: 14/05/1979",
            ][..],
            &["Apellidos: RIVERA ORTEGA", "Nombre: ALEX", "F. Nac: 14/05/1979"],
            // private hospital group: an age suffix on the label, after another label on the line
            &[
                "Paciente: RIVERA ORTEGA, ALEX",
                "Cobertura: PRIVADA      Fecha de nacimiento (edad): 14/05/1979 (47 años)",
            ],
            &["Paciente: RIVERA ORTEGA, ALEX    F.Nac: 14/05/1979"],
            &["Paciente: RIVERA ORTEGA, ALEX    Fecha Nac: 14/05/1979"],
            // label alone on its line, value on the next
            &["Nombre:", "ALEX RIVERA ORTEGA", "Fecha nacimiento:", "14/05/1979"],
            &["Paciente: RIVERA ORTEGA, ALEX      F. nacimiento:", "14/05/1979"],
            // ordinal surname labels, on one line or one per line
            &[
                "1er Apellido: RIVERA   2º Apellido: ORTEGA   Nombre: ALEX",
                "F. Nac: 14/05/1979",
            ],
            &[
                "1º Apellido: RIVERA   2º Apellido: ORTEGA   Nombre: ALEX",
                "F. Nac: 14/05/1979",
            ],
            &[
                "1er Apellido: RIVERA",
                "2º Apellido: ORTEGA",
                "Nombre: ALEX",
                "F. Nac: 14/05/1979",
            ],
            &[
                "Apellido 1: RIVERA",
                "Apellido 2: ORTEGA",
                "Nombre: ALEX",
                "F. Nac: 14/05/1979",
            ],
            &[
                "Apellido 1: RIVERA   Apellido 2: ORTEGA   Nombre: ALEX",
                "F. Nac: 14/05/1979",
            ],
            // a doctor's value that ends in a title does not hide the patient's label after it
            &[
                "Medico: SANZ GIL, DR   Paciente: RIVERA ORTEGA, ALEX",
                "F. nacimiento: 14/05/1979",
            ],
            &[
                "Solicitante: DRA   Nombre: ALEX RIVERA ORTEGA",
                "F. nacimiento: 14/05/1979",
            ],
            // the same with one space before the patient's label
            &[
                "Medico: SANZ GIL, DR Paciente: RIVERA ORTEGA, ALEX",
                "F. Nac: 14/05/1979",
            ],
            // a staff word before the patient's own label, with no `del` joining them, is not that label's
            &[
                "Solicitante: PEDRO SANZ GIL, FACULTATIVO   Paciente: RIVERA ORTEGA, ALEX",
                "F. nacimiento: 14/05/1979",
            ],
            &["Médico   Paciente: RIVERA ORTEGA, ALEX", "F. Nac: 14/05/1979"],
            // a doctor's heading before the patient's line does not hide it
            &[
                "Médico   Nombre: PEDRO SANZ GIL",
                "Paciente: RIVERA ORTEGA, ALEX",
                "F. Nac: 14/05/1979",
            ],
            // `usuario` is how public health cards name the patient
            &["Nombre del usuario: ALEX RIVERA ORTEGA", "F. Nac: 14/05/1979"],
            &["Nombre de la usuaria: ALEX RIVERA ORTEGA", "F. Nac: 14/05/1979"],
        ] {
            assert_eq!(against_full_name(lines), "matched", "{lines:?}");
        }
    }

    #[test]
    fn birth_labels_with_an_age_suffix_or_no_dot() {
        for line in [
            "Cobertura: PRIVADA   Fecha de nacimiento (edad): 14/05/1979 (47 años)",
            "F. Nac: 14/05/1979",
            "F.Nac: 14/05/1979",
            "Fecha Nac: 14/05/1979",
            "Fecha nacimiento: 14/05/1979",
            "F. de nacimiento: 14/05/1979",
            "F. de nac.: 14/05/1979",
            "F. de nac: 14/05/1979",
            "Fecha de nac.: 14/05/1979",
            "Fecha de nac: 14/05/1979",
            "Nacimiento: 14/05/1979",
            // the place of birth is no birth date, and does not hide the one after it
            "Lugar de nacimiento: MURCIA   F. Nac: 14/05/1979",
            "País de nacimiento: ESPAÑA   F. Nac: 14/05/1979",
            "Provincia de nacimiento: MURCIA   F. Nac: 14/05/1979",
            "Localidad de nacimiento: LORCA   F. Nac: 14/05/1979",
            "Municipio de nacimiento: LORCA   F. Nac: 14/05/1979",
        ] {
            assert_eq!(page(&[line]).birth_date, Some(d(1979, 5, 14)), "{line}");
        }
        assert_eq!(page(&["Lugar de nacimiento: MURCIA"]).birth_date, None);
    }

    #[test]
    fn the_matcher_stays_strict() {
        // another person's surnames and name
        assert_eq!(
            against_full_name(&["Apellidos: ORTEGA      Nombre: CARMEN", "F. Nac: 30/01/1955"]),
            "mismatch"
        );
        // the same given name with other surnames
        assert_eq!(
            against_full_name(&["Apellidos: RIVERA SANZ      Nombre: ALEX", "F. Nac: 14/05/1979"]),
            "mismatch"
        );
        // the right name, another birth date
        assert_eq!(
            against_full_name(&["Apellidos: RIVERA ORTEGA      Nombre: ALEX", "F. Nac: 15/05/1979"]),
            "mismatch"
        );
        assert_eq!(
            against_full_name(&[
                "Paciente: RIVERA ORTEGA, ALEX",
                "Cobertura: PRIVADA   Fecha de nacimiento (edad): 15/05/1979 (47 años)",
            ]),
            "mismatch"
        );
        // only the given name still is not the full-name profile
        assert_eq!(against_full_name(&["Nombre: ALEX", "F. Nac: 14/05/1979"]), "mismatch");
    }

    #[test]
    fn a_doctor_is_never_read_as_the_patient() {
        for lines in [
            &["Médico: ALEX RIVERA ORTEGA"][..],
            &["Responsable: ALEX RIVERA ORTEGA"],
            &["Responsable:", "ALEX RIVERA ORTEGA"],
            &["Nombre del médico: ALEX RIVERA ORTEGA"],
            &["Médico del paciente: ALEX RIVERA ORTEGA"],
            &["Doctor name: ALEX RIVERA ORTEGA"],
            &["Nombre:", "Médico: ALEX RIVERA ORTEGA"],
            &["Nombre:", "Responsable: ALEX RIVERA ORTEGA"],
            &["Nombre:", "Médico solicitante: ALEX RIVERA ORTEGA"],
            &["Nombre:", "ALEX RIVERA ORTEGA (Médico solicitante)"],
            &["Nombre:", "RIVERA ORTEGA, ALEX, DR"],
        ] {
            assert_eq!(page(lines).patient_name, None, "{lines:?}");
        }
        // a doctor under a lone name label does not hide the patient's label after it
        assert_eq!(
            page(&[
                "Nombre:",
                "PEDRO SANZ GIL (Médico solicitante)",
                "Paciente: RIVERA ORTEGA, ALEX",
            ])
            .patient_name
            .as_deref(),
            Some("RIVERA ORTEGA, ALEX")
        );
        // a staff word or heading before a name label names the doctor
        for lines in [
            &[
                "Médico   Nombre: PEDRO SANZ GIL",
                "Paciente: RIVERA ORTEGA, ALEX",
                "F. Nac: 14/05/1979",
            ][..],
            &["Datos del médico    Nombre: PEDRO SANZ GIL", "F. Nac: 14/05/1979"],
            &["Médico solicitante\tNombre: PEDRO SANZ GIL", "F. Nac: 14/05/1979"],
            &["Médico, Nombre: PEDRO SANZ GIL", "F. Nac: 14/05/1979"],
            &["Dr.   Nombre: PEDRO SANZ GIL", "F. Nac: 14/05/1979"],
            &["Médico  del paciente: PEDRO SANZ GIL", "F. Nac: 14/05/1979"],
            &[
                "Paciente: RIVERA ORTEGA, ALEX Médico del paciente: PEDRO SANZ GIL",
                "F. Nac: 14/05/1979",
            ],
        ] {
            let name = page(lines).patient_name;
            assert!(
                name.as_deref().map(name_tokens) != Some(name_tokens("PEDRO SANZ GIL")),
                "{lines:?} read {name:?}"
            );
        }
        // the doctor's surnames are not the patient's
        assert_eq!(
            page(&["Apellidos del médico: RIVERA ORTEGA   Nombre: ALEX"])
                .patient_name
                .as_deref(),
            Some("ALEX")
        );
        // a doctor's label after the patient's ends the patient's name
        assert_eq!(
            page(&["Paciente: RIVERA ORTEGA, ALEX   Médico: DR. SANZ GIL"])
                .patient_name
                .as_deref(),
            Some("RIVERA ORTEGA, ALEX")
        );
    }

    #[test]
    fn a_next_line_value_is_read_only_when_it_is_not_a_label() {
        assert_eq!(page(&["Nombre:", "F. Nac: 14/05/1979"]).patient_name, None);
        assert_eq!(page(&["Fecha nacimiento:", "Nombre: ALEX"]).birth_date, None);
        // a section heading under a lone label is not a name: one word, or a document-type word
        assert_eq!(page(&["Paciente:", "ORINA"]).patient_name, None);
        assert_eq!(page(&["Paciente:", "Bioquímica general"]).patient_name, None);
        // nor an address line
        assert_eq!(page(&["Paciente:", "Calle Mayor 12"]).patient_name, None);
        assert_eq!(page(&["Fecha nacimiento:", "RIVERA ORTEGA"]).birth_date, None);
        // nor a line that opens with a label of its own, known to the table or not
        assert_eq!(
            page(&["Paciente:", "Centro: HOSPITAL GENERAL", "F. Nac: 14/05/1979"]).patient_name,
            None
        );
        assert_eq!(page(&["Paciente:", "Remitido por: SANZ GIL PEDRO"]).patient_name, None);
        // a label with a number in it is still a label: a visit date is no birth date
        assert_eq!(
            page(&[
                "Paciente: RIVERA ORTEGA, ALEX",
                "Fecha nacimiento:",
                "Visita 1: 14/09/2026"
            ])
            .birth_date,
            None
        );
        // a date or a date and time under a lone date label is read, with or without a month name
        assert_eq!(
            page(&["Fecha nacimiento:", "14/09/2026"]).birth_date,
            Some(d(2026, 9, 14))
        );
        assert_eq!(
            page(&["Fecha nacimiento:", "14 sep 2026"]).birth_date,
            Some(d(2026, 9, 14))
        );
        for next in [
            "14/09/2026 10:30",
            "14/09/2026 a las 10:30",
            "10:30 14/09/2026",
            "14 sep 2026 10:30",
            "14 septiembre 2026 10:30",
        ] {
            assert_eq!(
                page(&["Fecha de toma:", next]).collected_at,
                d(2026, 9, 14).and_hms_opt(10, 30, 0),
                "{next}"
            );
        }
        // nor a line that holds a known label without a colon
        assert_eq!(page(&["Nombre:", "Médico SANZ GIL PEDRO"]).patient_name, None);
        assert_eq!(page(&["Nombre:", "Cobertura PRIVADA SANITAS"]).patient_name, None);
        // nor an institution or a doctor printed under the label
        for next in [
            "HOSPITAL GENERAL UNIVERSITARIO",
            "Centro de Salud Norte",
            "Clínica San Rafael",
            "Dr. Pedro Sanz Gil",
            "Dra. Elena Ruiz Mora",
        ] {
            assert_eq!(
                page(&["Nombre:", next, "F. Nac: 14/05/1979"]).patient_name,
                None,
                "{next}"
            );
            assert_eq!(page(&["Paciente:", next]).patient_name, None, "{next}");
        }
        // a lone surname on the next line is read
        assert_eq!(
            page(&["Apellidos:", "RIVERA ORTEGA", "Nombre: ALEX"])
                .patient_name
                .as_deref(),
            Some("RIVERA ORTEGA, ALEX")
        );
    }

    #[test]
    fn a_one_word_given_name_under_its_label_joins_the_surnames() {
        for lines in [
            &["Apellidos:", "RIVERA ORTEGA", "Nombre:", "ALEX", "F. Nac: 14/05/1979"][..],
            &["Apellidos: RIVERA ORTEGA", "Nombre:", "ALEX", "F. Nac: 14/05/1979"],
            &["Nombre:", "ALEX", "Apellidos:", "RIVERA ORTEGA", "F. Nac: 14/05/1979"],
            &[
                "Nombre:",
                "ALEX",
                "Primer apellido: RIVERA",
                "Segundo apellido: ORTEGA",
                "F. Nac: 14/05/1979",
            ],
        ] {
            assert_eq!(against_full_name(lines), "matched", "{lines:?}");
        }
        let c = page(&[
            "Apellidos:",
            "NAVARRO PRIETO",
            "Nombre:",
            "INÉS",
            "F. Nac:",
            "03/09/1984",
        ]);
        assert_eq!(
            identity_match(
                c.patient_name.as_deref(),
                c.birth_date,
                "Inés Navarro Prieto",
                Some(d(1984, 9, 3))
            ),
            "matched"
        );
        // without a surname label on the page one word under the label is no name (a heading)
        assert_eq!(page(&["Paciente:", "ORINA"]).patient_name, None);
        // and a department heading is no given name, even next to surnames
        for heading in ["URGENCIAS", "Consultas", "RESULTADOS", "Microbiología", "ORINA"] {
            assert_eq!(
                page(&["Apellidos: RIVERA ORTEGA", "Nombre:", heading, "F. Nac: 14/05/1979"]).patient_name,
                None,
                "{heading}"
            );
        }
        assert_eq!(page(&["Nombre:", "ALEX", "F. Nac: 14/05/1979"]).patient_name, None);
        // a value on the label's own line still wins over one word under another label
        assert_eq!(
            page(&["Apellidos: RIVERA ORTEGA", "Nombre: ALEX", "Paciente:", "ORINA"])
                .patient_name
                .as_deref(),
            Some("RIVERA ORTEGA, ALEX")
        );
    }

    #[test]
    fn a_name_label_for_someone_else_is_not_the_patient() {
        let p = |lines: &[String]| classify(lines).patient_name;
        for who in [
            "del tutor",
            "del titular",
            "del padre",
            "de la madre",
            "del asegurado",
            "del asegurado/a",
            "del tutor legal",
            "del padre o tutor",
            // a slash, a dash or an ordinal in the role, or two connectors
            "del tutor/a",
            "del padre/madre",
            "del tutor-a",
            "del 2º tutor",
            "del/de la tutor/a",
        ] {
            assert_eq!(p(&[format!("Nombre {who}: INÉS NAVARRO PRIETO")]), None, "{who}");
            assert_eq!(
                p(&["Nombre: INÉS".into(), format!("Apellidos {who}: NAVARRO PRIETO")]).as_deref(),
                Some("INÉS"),
                "{who}"
            );
            assert_eq!(
                p(&[format!(
                    "Paciente: ROSA GIL HERRERA   Nombre {who}: INÉS NAVARRO PRIETO"
                )])
                .as_deref(),
                Some("ROSA GIL HERRERA"),
                "{who}"
            );
        }
        // a guardian's surnames never complete the patient's given name into a match
        for who in ["del tutor legal", "del padre o tutor"] {
            let lines = [
                "Nombre: ALEX".to_string(),
                format!("Apellidos {who}: RIVERA ORTEGA"),
                "Fecha de nacimiento: 14/05/1979".to_string(),
            ];
            let c = classify(&lines);
            assert_eq!(c.patient_name.as_deref(), Some("ALEX"), "{who}");
            assert_ne!(
                identity_match(
                    c.patient_name.as_deref(),
                    c.birth_date,
                    "Alex Rivera Ortega",
                    Some(d(1979, 5, 14))
                ),
                "matched",
                "{who}"
            );
        }
        // an ordinal before the role still names someone else
        assert_eq!(
            page(&["Nombre: ALEX", "Apellidos del 2º tutor: RIVERA ORTEGA"])
                .patient_name
                .as_deref(),
            Some("ALEX")
        );
        // a surname that starts with `de` or `del` after a line-start label with no colon is the patient's
        let c = page(&["Paciente DEL RÍO ORTEGA, ALEX", "F. Nac: 14/05/1979"]);
        assert_eq!(c.patient_name.as_deref(), Some("DEL RÍO ORTEGA, ALEX"));
        assert_eq!(
            identity_match(
                c.patient_name.as_deref(),
                c.birth_date,
                "Alex del Río Ortega",
                Some(d(1979, 5, 14))
            ),
            "matched"
        );
        assert_eq!(
            page(&["Apellidos DE LA FUENTE GIL", "Nombre: ALEX"])
                .patient_name
                .as_deref(),
            Some("DE LA FUENTE GIL, ALEX")
        );
        // a qualifier in parentheses names someone else too, also with the name on the next line
        assert_eq!(page(&["Nombre (del titular): INÉS NAVARRO PRIETO"]).patient_name, None);
        assert_eq!(page(&["Nombre (titular): INÉS NAVARRO PRIETO"]).patient_name, None);
        assert_eq!(
            page(&[
                "Nombre (del titular):",
                "INÉS NAVARRO PRIETO",
                "Paciente: ROSA GIL HERRERA",
                "F. Nac: 03/09/1984",
            ])
            .patient_name
            .as_deref(),
            Some("ROSA GIL HERRERA")
        );
        // and the patient's own note still reads, as does a note with no word in it
        assert_eq!(
            page(&["Nombre (paciente): ALEX RIVERA ORTEGA"]).patient_name.as_deref(),
            Some("ALEX RIVERA ORTEGA")
        );
        assert_eq!(
            against_full_name(&[
                "Apellidos (1º y 2º): RIVERA ORTEGA   Nombre: ALEX",
                "F. Nac: 14/05/1979"
            ]),
            "matched"
        );
        // the titular's line before the patient's does not make the page Inés's
        let c = page(&[
            "Nombre del titular: INÉS NAVARRO PRIETO",
            "Paciente: ROSA GIL HERRERA",
            "F. Nac: 03/09/1984",
        ]);
        assert_eq!(c.patient_name.as_deref(), Some("ROSA GIL HERRERA"));
        assert_eq!(
            identity_match(
                c.patient_name.as_deref(),
                c.birth_date,
                "Inés Navarro Prieto",
                Some(d(1984, 9, 3))
            ),
            "mismatch"
        );
        // the patient's own long label still reads, and names the kind of its value
        for label in [
            "Apellidos del paciente",
            "Apellido del paciente",
            "Apellido de la paciente",
            "Apellidos del/de la paciente",
        ] {
            assert_eq!(
                against_full_name(&[&format!("{label}: RIVERA ORTEGA   Nombre: ALEX"), "F. Nac: 14/05/1979"]),
                "matched",
                "{label}"
            );
        }
        assert_eq!(
            page(&["Nombre del paciente: ALEX RIVERA ORTEGA"])
                .patient_name
                .as_deref(),
            Some("ALEX RIVERA ORTEGA")
        );
    }

    /// A child's page that prints the guardian's block before the patient's. Alex, the guardian, is the
    /// full-name profile born 1979-05-14; the patient is Lucía Sanz Rivera, born 2015-02-01.
    #[test]
    fn a_guardian_block_before_the_patient_never_matches_the_guardian() {
        let patient = ["Paciente: LUCÍA SANZ RIVERA", "Fecha de nacimiento: 01/02/2015"];
        for guardian in [
            // a slash in the role word
            &[
                "Apellidos del tutor/a: RIVERA ORTEGA",
                "Nombre del tutor/a: ALEX",
                "Fecha de nacimiento del tutor/a: 14/05/1979",
            ][..],
            &[
                "Apellidos del padre/madre: RIVERA ORTEGA",
                "Nombre del padre/madre: ALEX",
                "F. Nac. del padre/madre: 14/05/1979",
            ],
            // one label for the whole name
            &[
                "Apellidos y nombre del tutor/a: RIVERA ORTEGA, ALEX",
                "Fecha de nacimiento del tutor/a: 14/05/1979",
            ],
            // no colon after the role word
            &[
                "Apellidos del tutor RIVERA ORTEGA",
                "Nombre del tutor ALEX",
                "Fecha de nacimiento del tutor 14/05/1979",
            ],
            &[
                "Apellidos del tutor legal RIVERA ORTEGA",
                "Nombre del tutor legal ALEX",
                "F. Nac. del tutor legal 14/05/1979",
            ],
            &[
                "Apellidos del 2º tutor RIVERA ORTEGA",
                "Nombre del 2º tutor ALEX",
                "F. Nac. del 2º tutor 14/05/1979",
            ],
            // the role in parentheses, with no colon
            &[
                "Apellidos (tutor) RIVERA ORTEGA",
                "Nombre (tutor) ALEX",
                "F. Nac. (tutor) 14/05/1979",
            ],
            // the guardian's name on the patient's own line
            &[
                "Paciente: LUCÍA SANZ RIVERA Nombre del tutor/a: ALEX RIVERA ORTEGA",
                "F. Nac. del tutor/a: 14/05/1979",
            ],
            &[
                "Paciente: LUCÍA SANZ RIVERA Nombre del padre, madre o tutor: ALEX RIVERA ORTEGA",
                "F. Nac. del padre, madre o tutor: 14/05/1979",
            ],
            // more than five words between the label and its colon
            &[
                "Apellidos del tutor o representante legal del menor: RIVERA ORTEGA",
                "Nombre del tutor o representante legal del menor: ALEX",
                "F. Nac. del tutor o representante legal del menor: 14/05/1979",
            ],
            // the role with no `de` before it
            &["Nombre tutor: ALEX RIVERA ORTEGA", "F. Nac. tutor: 14/05/1979"],
            &[
                "Apellidos tutor RIVERA ORTEGA",
                "Nombre tutor ALEX",
                "F. Nac. tutor 14/05/1979",
            ],
        ] {
            let lines: Vec<&str> = guardian.iter().chain(&patient).copied().collect();
            assert_ne!(against_full_name(&lines), "matched", "{lines:?}");
            assert_eq!(against_child(&lines), "matched", "{lines:?}");
        }
        // a guardian's label on the patient's line ends the patient's name, also one no whose-rule parses
        for (line, name) in [
            (
                "Paciente: LUCÍA SANZ RIVERA Nombre del tutor/a: ALEX RIVERA ORTEGA",
                "LUCÍA SANZ RIVERA",
            ),
            (
                "Paciente: LUCÍA SANZ RIVERA Nombre del padre, madre o tutor: ALEX RIVERA ORTEGA",
                "LUCÍA SANZ RIVERA",
            ),
            (
                "Paciente: LUCÍA SANZ Nombre del padre, madre o tutor: ALEX RIVERA ORTEGA",
                "LUCÍA SANZ",
            ),
            ("Paciente: LUCÍA SANZ Nombre tutor: ALEX RIVERA ORTEGA", "LUCÍA SANZ"),
            (
                "Paciente: LUCÍA SANZ Apellidos de quien firma (tutor): RIVERA ORTEGA",
                "LUCÍA SANZ",
            ),
            (
                "Paciente: LUCÍA SANZ F. Nac. (del padre, madre o tutor legal): 14/05/1979",
                "LUCÍA SANZ",
            ),
        ] {
            assert_eq!(page(&[line]).patient_name.as_deref(), Some(name), "{line}");
        }
        // another Alex: the guardian's surnames never complete the patient's given name
        let lines = [
            "Apellidos del tutor RIVERA ORTEGA",
            "Nombre: ALEX",
            "Apellidos: SANZ GIL",
            "Fecha de nacimiento: 14/05/1979",
        ];
        assert_eq!(page(&lines).patient_name.as_deref(), Some("SANZ GIL, ALEX"));
        assert_eq!(against_full_name(&lines), "mismatch");
    }

    /// A heading line over the guardian's block makes the plain labels under it the guardian's.
    #[test]
    fn a_block_headed_for_someone_else_is_not_the_patients() {
        let alex = ["Apellidos: RIVERA ORTEGA", "Nombre: ALEX", "F. Nac: 14/05/1979"];
        let lucia = ["Apellidos: SANZ RIVERA", "Nombre: LUCÍA", "F. Nac: 01/02/2015"];
        for (theirs, ours) in [
            ("DATOS DEL TUTOR", "DATOS DEL PACIENTE"),
            ("DATOS DEL 2º TUTOR", "DATOS DEL PACIENTE"),
            ("Datos del padre/madre o tutor legal:", "Datos del menor:"),
            ("DATOS DE LA MADRE", "Paciente"),
            ("Datos del representante legal", "Datos del usuario"),
        ] {
            let lines: Vec<&str> = [theirs]
                .iter()
                .chain(&alex)
                .chain(&[ours])
                .chain(&lucia)
                .copied()
                .collect();
            assert_ne!(against_full_name(&lines), "matched", "{lines:?}");
            assert_eq!(against_child(&lines), "matched", "{lines:?}");
        }
        // a `Paciente:` line opens the patient's block too
        let lines = [
            "DATOS DEL TUTOR",
            "Nombre y apellidos: ALEX RIVERA ORTEGA",
            "F. Nac: 14/05/1979",
            "Paciente: LUCÍA SANZ RIVERA",
            "F. Nac: 01/02/2015",
        ];
        assert_ne!(against_full_name(&lines), "matched");
        assert_eq!(against_child(&lines), "matched");
        // values on the line under their labels follow their heading too
        let lines = [
            "DATOS DEL TUTOR",
            "Nombre:",
            "ALEX RIVERA ORTEGA",
            "Apellidos: RIVERA ORTEGA",
            "Nombre:",
            "ALEX",
            "F. Nac:",
            "14/05/1979",
            "DATOS DEL PACIENTE",
            "Nombre:",
            "LUCÍA SANZ RIVERA",
            "F. Nac:",
            "01/02/2015",
        ];
        assert_ne!(against_full_name(&lines), "matched");
        assert_eq!(against_child(&lines), "matched");
        // with no patient heading after it, nothing under the guardian's heading is read
        let c = page(&lines[..3]);
        assert_eq!((c.patient_name, c.birth_date), (None, None));
        // the patient's block first, then the guardian's: the patient's
        let lines: Vec<&str> = ["DATOS DEL PACIENTE"]
            .iter()
            .chain(&lucia)
            .chain(&["DATOS DEL TUTOR"])
            .chain(&alex)
            .copied()
            .collect();
        assert_eq!(against_child(&lines), "matched");
        // a heading under a lone name label is no name, and the patient's label after it still reads
        let lines = [
            "Nombre:",
            "DATOS DEL TUTOR",
            "Nombre y apellidos: ALEX RIVERA ORTEGA",
            "F. Nac: 14/05/1979",
            "Paciente: LUCÍA SANZ RIVERA",
            "F. Nac: 01/02/2015",
        ];
        assert_eq!(page(&lines).patient_name.as_deref(), Some("LUCÍA SANZ RIVERA"));
        assert_eq!(against_child(&lines), "matched");
        assert_eq!(
            page(&["Nombre:", "DATOS DEL PACIENTE", "Nombre: LUCÍA SANZ RIVERA"])
                .patient_name
                .as_deref(),
            Some("LUCÍA SANZ RIVERA")
        );
        // a patient label qualified for the guardian does not end the guardian's block
        for qualified in ["Paciente (tutor):", "Paciente del tutor: SÍ", "Paciente tutor"] {
            let lines: Vec<&str> = ["DATOS DEL TUTOR", qualified]
                .iter()
                .chain(&alex)
                .chain(&["DATOS DEL PACIENTE"])
                .chain(&lucia)
                .copied()
                .collect();
            assert_ne!(against_full_name(&lines), "matched", "{lines:?}");
            assert_eq!(against_child(&lines), "matched", "{lines:?}");
        }
        // a heading for the patient's own data reads as usual
        let lines: Vec<&str> = ["Datos del paciente"].iter().chain(&alex).copied().collect();
        assert_eq!(against_full_name(&lines), "matched");
    }

    #[test]
    fn a_birth_label_for_someone_else_is_not_the_patients_birth_date() {
        for guardian in [
            "Fecha de nacimiento del tutor: 14/05/1979",
            "Fecha de nacimiento del tutor/a: 14/05/1979",
            "Fecha de nacimiento de la madre: 14/05/1979",
            "F. Nac. del titular: 14/05/1979",
            "F. Nac. del 2º tutor: 14/05/1979",
            "Fecha de nacimiento del tutor 14/05/1979",
            "Fecha de nacimiento (tutor): 14/05/1979",
            "F. Nac. (del padre) 14/05/1979",
            "F. Nac. tutor: 14/05/1979",
            // the note at the start of the value
            "F. Nac.: (tutor) 14/05/1979",
            // short non-patient notes on birth labels (M1)
            "Fecha de nacimiento (de quien firma): 14/05/1979",
            "F. Nac (de quien firma): 14/05/1979",
            "Cobertura: PRIVADA   Fecha de nacimiento (de quien firma): 14/05/1979",
            "F. Nac (firmante): 14/05/1979",
            "F. Nac (asegurado): 14/05/1979",
            "F. Nac (solicitante): 14/05/1979",
            "F. Nac (beneficiario): 14/05/1979",
            "F. Nac (cónyuge): 14/05/1979",
            "F. Nac.: (firmante) 14/05/1979",
            // a note too long to read as one
            "F. Nac. (del padre, madre o tutor legal): 14/05/1979",
        ] {
            assert_eq!(page(&[guardian]).birth_date, None, "{guardian}");
            assert_eq!(
                page(&[guardian, "Fecha de nacimiento: 01/02/2015"]).birth_date,
                Some(d(2015, 2, 1)),
                "{guardian}"
            );
            assert_eq!(
                page(&[&format!("Paciente: LUCÍA SANZ RIVERA {guardian}"), "F. Nac: 01/02/2015"]).birth_date,
                Some(d(2015, 2, 1)),
                "{guardian}"
            );
        }
        // and on the line under the label
        assert_eq!(page(&["F. Nac.:", "(tutor) 14/05/1979"]).birth_date, None);
        assert_eq!(
            page(&["F. Nac.:", "(tutor) 14/05/1979", "Fecha de nacimiento: 01/02/2015"]).birth_date,
            Some(d(2015, 2, 1))
        );
        assert_eq!(page(&["F. Nac.:", "(edad) 01/02/2015"]).birth_date, Some(d(2015, 2, 1)));
        // the patient's own birth labels still read, notes included
        for line in [
            "Fecha de nacimiento del paciente: 01/02/2015",
            "Fecha de nacimiento de la paciente: 01/02/2015",
            "Fecha de nacimiento del/de la paciente: 01/02/2015",
            "F. Nac. (paciente): 01/02/2015",
            "Fecha de nacimiento (edad): 01/02/2015 (10 años)",
            "Fecha de nacimiento (dd/mm/aaaa): 01/02/2015",
            "Fecha de nacimiento (yyyy-mm-dd): 01/02/2015",
            "F. Nac. (menor): 01/02/2015",
            "F. Nac.: (edad) 01/02/2015",
            "Paciente: LUCÍA SANZ RIVERA Fecha de nacimiento del paciente: 01/02/2015",
        ] {
            assert_eq!(page(&[line]).birth_date, Some(d(2015, 2, 1)), "{line}");
        }
    }

    /// The text layer joins a line's words with one space, so these lines are printed the way `classify`
    /// reads them from a PDF.
    #[test]
    fn the_rest_of_a_label_read_as_its_value_is_nobodys_name() {
        // a label for someone else that no whose-rule parses still ends in a colon: never the patient
        for guardian in [
            "Apellidos de quien firma (tutor): RIVERA ORTEGA",
            "Apellidos de quien acompaña al menor (DNI): RIVERA ORTEGA",
            "Apellidos del/de la tutor/a: RIVERA ORTEGA",
            "Apellidos (tutor): RIVERA ORTEGA",
            "Apellidos (tutor) RIVERA ORTEGA",
        ] {
            assert_eq!(
                page(&[guardian, "Nombre: ALEX"]).patient_name.as_deref(),
                Some("ALEX"),
                "{guardian}"
            );
        }
        for guardian in [
            "Fecha de nacimiento de quien firma (tutor): 14/05/1979",
            "F. Nac. del/de la tutor/a: 14/05/1979",
            // a note too long to read as one, that names no role
            "Fecha de nacimiento (de quien firma el documento): 14/05/1979",
        ] {
            assert_eq!(page(&[guardian]).birth_date, None, "{guardian}");
        }
        // a value that opens with a note is no name, on the label's line or under it
        assert_eq!(page(&["Nombre: (tutor) ALEX RIVERA ORTEGA"]).patient_name, None);
        assert_eq!(page(&["Nombre:", "(tutor) ALEX RIVERA ORTEGA"]).patient_name, None);
        // the patient's name followed by a label the table does not know still finds its profile
        assert_eq!(
            against_full_name(&[
                "Apellidos: RIVERA ORTEGA Nombre: ALEX CIP: MURC790514",
                "F. Nac: 14/05/1979"
            ]),
            "matched"
        );
        assert_eq!(
            against_full_name(&["Paciente: RIVERA ORTEGA, ALEX Habitación: 204", "F. Nac: 14/05/1979"]),
            "matched"
        );
        // and so does a surname that starts with `de` before a label the table does not know
        let c = page(&[
            "Apellidos: DE LA FUENTE GIL CIP: MURC790514 Nombre: ALEX",
            "F. Nac: 14/05/1979",
        ]);
        assert_eq!(
            identity_match(
                c.patient_name.as_deref(),
                c.birth_date,
                "Alex de la Fuente Gil",
                Some(d(1979, 5, 14))
            ),
            "matched"
        );
        // and a surname that starts with `de` after a label with no colon
        let c = page(&["Paciente DEL RÍO ORTEGA, ALEX Edad: 47", "F. Nac: 14/05/1979"]);
        assert_eq!(c.patient_name.as_deref(), Some("DEL RÍO ORTEGA, ALEX"));
    }

    #[test]
    fn a_page_that_also_names_another_household_member_never_auto_matches() {
        let alex = ("Alex Rivera Ortega", Some(d(1979, 5, 14)));
        let lucia = ("Lucía Sanz Rivera", Some(d(2015, 2, 1)));
        let alex_others = [HouseholdMember {
            display_name: lucia.0,
            birth_date: lucia.1,
        }];
        let lucia_others = [HouseholdMember {
            display_name: alex.0,
            birth_date: alex.1,
        }];
        let check = |lines: &[&str], who: (&str, Option<NaiveDate>), others: &[HouseholdMember<'_>]| {
            let owned: Vec<String> = lines.iter().map(|l| (*l).to_string()).collect();
            let c = classify(&owned);
            identity_match_in_household(&owned, c.patient_name.as_deref(), c.birth_date, who.0, who.1, others)
        };

        // H1 bare / non-DATOS headings and DATOS variants
        for heading in [
            "TUTOR LEGAL",
            "TUTOR:",
            "PADRE / MADRE",
            "TITULAR",
            "REPRESENTANTE LEGAL",
            "IDENTIFICACIÓN DEL TUTOR",
            "DATOS TUTOR",
            "DATOS DE LOS PADRES",
            "DATOS DE LOS TUTORES",
            "DATOS PERSONALES DEL TUTOR",
            "DATOS DEL ASEGURADO",
        ] {
            let lines = [
                heading,
                "Apellidos: RIVERA ORTEGA",
                "Nombre: ALEX",
                "F. Nac: 14/05/1979",
                "Paciente: LUCÍA SANZ RIVERA",
                "Fecha de nacimiento: 01/02/2015",
            ];
            assert_ne!(check(&lines, alex, &alex_others), "matched", "H1 heading {heading}");
        }

        // H1 same-line heading, two-column heading, premature Paciente reset
        for (tag, lines) in [
            (
                "H1 same-line heading",
                &[
                    "Datos del tutor: Apellidos: RIVERA ORTEGA Nombre: ALEX F. Nac: 14/05/1979",
                    "Paciente: LUCÍA SANZ RIVERA",
                    "Fecha de nacimiento: 01/02/2015",
                ][..],
            ),
            (
                "H1 two-column heading",
                &[
                    "DATOS DEL TUTOR: DATOS DEL PACIENTE:",
                    "Apellidos: RIVERA ORTEGA Apellidos: SANZ RIVERA",
                    "Nombre: ALEX Nombre: LUCÍA",
                    "F. Nac: 14/05/1979 F. Nac: 01/02/2015",
                ],
            ),
            (
                "H1 premature reset Paciente: -",
                &[
                    "DATOS DEL TUTOR",
                    "Paciente: -",
                    "Apellidos: RIVERA ORTEGA",
                    "Nombre: ALEX",
                    "F. Nac: 14/05/1979",
                    "Paciente: LUCÍA SANZ RIVERA",
                    "Fecha de nacimiento: 01/02/2015",
                ],
            ),
            (
                "H1 premature reset Paciente 1:",
                &[
                    "DATOS DEL TUTOR",
                    "Paciente 1:",
                    "Apellidos: RIVERA ORTEGA",
                    "Nombre: ALEX",
                    "F. Nac: 14/05/1979",
                    "Paciente: LUCÍA SANZ RIVERA",
                    "Fecha de nacimiento: 01/02/2015",
                ],
            ),
            // H2 next-line trailing/leading role, same-line trailing role
            (
                "H2 next-line trailing role",
                &[
                    "Nombre:",
                    "ALEX RIVERA ORTEGA (Tutor legal)",
                    "F. Nac:",
                    "14/05/1979 (Tutor)",
                    "Paciente: LUCÍA SANZ RIVERA",
                    "F. Nac: 01/02/2015",
                ],
            ),
            (
                "H2 next-line leading role",
                &[
                    "Nombre:",
                    "Tutor ALEX RIVERA ORTEGA",
                    "F. Nac:",
                    "Tutor 14/05/1979",
                    "Paciente: LUCÍA SANZ RIVERA",
                    "F. Nac: 01/02/2015",
                ],
            ),
            (
                "H2 same-line trailing role",
                &[
                    "Apellidos: RIVERA ORTEGA (tutor)",
                    "Nombre: ALEX (tutor)",
                    "F. Nac: 14/05/1979 (tutor)",
                    "Paciente: LUCÍA SANZ RIVERA",
                    "F. Nac: 01/02/2015",
                ],
            ),
            // H2 no-colon role phrasing
            (
                "H2 de los padres no colon",
                &[
                    "Apellidos de los padres RIVERA ORTEGA",
                    "Nombre de los padres ALEX",
                    "F. Nac. de los padres 14/05/1979",
                    "Paciente: LUCÍA SANZ RIVERA",
                    "F. Nac: 01/02/2015",
                ],
            ),
            (
                "H2 segundo tutor no colon",
                &[
                    "Apellidos del segundo tutor RIVERA ORTEGA",
                    "Nombre del segundo tutor ALEX",
                    "F. Nac. del segundo tutor 14/05/1979",
                    "Paciente: LUCÍA SANZ RIVERA",
                    "F. Nac: 01/02/2015",
                ],
            ),
            (
                "H2 asegurado no colon",
                &[
                    "Apellidos del asegurado RIVERA ORTEGA",
                    "Nombre del asegurado ALEX",
                    "F. Nac. del asegurado 14/05/1979",
                    "Paciente: LUCÍA SANZ RIVERA",
                    "F. Nac: 01/02/2015",
                ],
            ),
            (
                "H2 firmante no colon",
                &[
                    "Apellidos del firmante RIVERA ORTEGA",
                    "Nombre del firmante ALEX",
                    "F. Nac. del firmante 14/05/1979",
                    "Paciente: LUCÍA SANZ RIVERA",
                    "F. Nac: 01/02/2015",
                ],
            ),
            (
                "H2 solicitante no colon",
                &[
                    "Apellidos del solicitante RIVERA ORTEGA",
                    "Nombre del solicitante ALEX",
                    "F. Nac. del solicitante 14/05/1979",
                    "Paciente: LUCÍA SANZ RIVERA",
                    "F. Nac: 01/02/2015",
                ],
            ),
            // H2 missing role labels in LABELS["other"] and mid-line ordinal+comma
            (
                "H2 inline Tutor: delimiter",
                &[
                    "Apellidos: SANZ Tutor: RIVERA ORTEGA Nombre: ALEX",
                    "F. Nac: 14/05/1979",
                    "Paciente: LUCÍA SANZ RIVERA",
                    "F. Nac: 01/02/2015",
                ],
            ),
            (
                "H2 inline Padre: delimiter",
                &[
                    "Apellidos: SANZ Padre: ALEX RIVERA ORTEGA Nombre: LUCÍA",
                    "F. Nac: 14/05/1979",
                    "F. Nac: 01/02/2015",
                ],
            ),
            (
                "H2 mid-line ordinal+comma",
                &[
                    "Paciente: LUCÍA SANZ Nombre del 2º tutor, madre o padre: ALEX RIVERA ORTEGA",
                    "F. Nac: 14/05/1979",
                ],
            ),
            // M1 short birth notes next to Alex's name on Lucía's page
            (
                "M1 de quien firma",
                &[
                    "Apellidos: RIVERA ORTEGA Nombre: ALEX",
                    "F. Nac (de quien firma): 14/05/1979",
                    "Paciente: LUCÍA SANZ RIVERA",
                    "F. Nac: 01/02/2015",
                ],
            ),
            (
                "M1 firmante",
                &[
                    "Apellidos: RIVERA ORTEGA Nombre: ALEX",
                    "F. Nac (firmante): 14/05/1979",
                    "Paciente: LUCÍA SANZ RIVERA",
                    "F. Nac: 01/02/2015",
                ],
            ),
            (
                "M1 asegurado",
                &[
                    "Apellidos: RIVERA ORTEGA Nombre: ALEX",
                    "F. Nac (asegurado): 14/05/1979",
                    "Paciente: LUCÍA SANZ RIVERA",
                    "F. Nac: 01/02/2015",
                ],
            ),
        ] {
            assert_ne!(check(lines, alex, &alex_others), "matched", "{tag}");
        }

        // Another member's name alone (accent/case-insensitive, any word order) downgrades matched -> hinted
        for variant in ["Sanz Rivera, Lucia", "LUCIA RIVERA SANZ", "rivera, lucía sanz"] {
            let lines = ["Paciente: RIVERA ORTEGA, ALEX", "F. Nac: 14/05/1979", variant];
            assert_eq!(check(&lines, alex, &alex_others), "hinted", "name variant {variant}");
        }

        // Another member's birth date alone in any supported date format downgrades matched -> hinted
        for date_str in [
            "01/02/2015",
            "01.02.2015",
            "01-02-2015",
            "2015-02-01",
            "1 feb 2015",
            "1 febrero 2015",
            "Feb 1, 2015",
        ] {
            let lines = ["Paciente: RIVERA ORTEGA, ALEX", "F. Nac: 14/05/1979", date_str];
            assert_eq!(check(&lines, alex, &alex_others), "hinted", "date format {date_str}");
        }

        // Positive controls: a page naming ONLY Lucía still matches Lucía; naming ONLY Alex still matches Alex
        assert_eq!(
            check(
                &["Apellidos: SANZ RIVERA", "Nombre: LUCÍA", "F. Nac: 01/02/2015"],
                lucia,
                &lucia_others
            ),
            "matched"
        );
        assert_eq!(
            check(
                &["Apellidos: RIVERA ORTEGA", "Nombre: ALEX", "F. Nac: 14/05/1979"],
                alex,
                &alex_others
            ),
            "matched"
        );
    }

    #[test]
    fn twins_with_shared_birth_date_match_alone_and_hint_together() {
        let twin_a = ("Lucía Sanz Rivera", Some(d(2015, 2, 1)));
        let twin_b = ("Mateo Sanz Rivera", Some(d(2015, 2, 1)));
        let parent = ("Alex Rivera Ortega", Some(d(1979, 5, 14)));
        let twin_a_others = [
            HouseholdMember {
                display_name: twin_b.0,
                birth_date: twin_b.1,
            },
            HouseholdMember {
                display_name: parent.0,
                birth_date: parent.1,
            },
        ];
        let check = |lines: &[&str], who: (&str, Option<NaiveDate>), others: &[HouseholdMember<'_>]| {
            let owned: Vec<String> = lines.iter().map(|l| (*l).to_string()).collect();
            let c = classify(&owned);
            identity_match_in_household(&owned, c.patient_name.as_deref(), c.birth_date, who.0, who.1, others)
        };

        // Single-twin page must auto-match Twin A despite Twin B sharing 2015-02-01.
        assert_eq!(
            check(
                &["Apellidos: SANZ RIVERA", "Nombre: LUCÍA", "F. Nac: 01/02/2015"],
                twin_a,
                &twin_a_others
            ),
            "matched"
        );

        // Page naming both twins must downgrade to hinted.
        assert_eq!(
            check(
                &[
                    "Apellidos: SANZ RIVERA",
                    "Nombre: LUCÍA",
                    "F. Nac: 01/02/2015",
                    "Hermano: MATEO SANZ RIVERA",
                ],
                twin_a,
                &twin_a_others
            ),
            "hinted"
        );

        // Page naming the parent (different name and birth date) next to Twin A must still give hinted.
        assert_eq!(
            check(
                &[
                    "Apellidos: SANZ RIVERA",
                    "Nombre: LUCÍA",
                    "F. Nac: 01/02/2015",
                    "Tutor: ALEX RIVERA ORTEGA",
                    "F. Nac: 14/05/1979",
                ],
                twin_a,
                &twin_a_others
            ),
            "hinted"
        );
        assert_eq!(
            check(
                &[
                    "Apellidos: SANZ RIVERA",
                    "Nombre: LUCÍA",
                    "F. Nac: 01/02/2015",
                    "14/05/1979",
                ],
                twin_a,
                &twin_a_others
            ),
            "hinted"
        );
    }

    #[test]
    fn subset_name_household_member_does_not_block_single_patient_match() {
        let target = ("Alex Rivera Ortega", Some(d(1979, 5, 14)));
        let shorter = ("Alex Rivera", Some(d(2008, 9, 10)));
        let target_others = [HouseholdMember {
            display_name: shorter.0,
            birth_date: shorter.1,
        }];
        let shorter_others = [HouseholdMember {
            display_name: target.0,
            birth_date: target.1,
        }];
        let check = |lines: &[&str], who: (&str, Option<NaiveDate>), others: &[HouseholdMember<'_>]| {
            let owned: Vec<String> = lines.iter().map(|l| (*l).to_string()).collect();
            let c = classify(&owned);
            identity_match_in_household(&owned, c.patient_name.as_deref(), c.birth_date, who.0, who.1, others)
        };

        // Single-patient page for "Alex Rivera Ortega" must auto-match even though "Alex Rivera"
        // is a subset of the target's own name tokens.
        assert_eq!(
            check(
                &["Apellidos: RIVERA ORTEGA", "Nombre: ALEX", "F. Nac: 14/05/1979"],
                target,
                &target_others
            ),
            "matched"
        );

        // When the shorter-named member's distinct birth date also appears on the page, downgrade to hinted.
        assert_eq!(
            check(
                &[
                    "Apellidos: RIVERA ORTEGA",
                    "Nombre: ALEX",
                    "F. Nac: 14/05/1979",
                    "10/09/2008",
                ],
                target,
                &target_others
            ),
            "hinted"
        );

        // Reverse: single-patient page for "Alex Rivera" auto-matches; page also naming Ortega hints.
        assert_eq!(
            check(
                &["Paciente: RIVERA, ALEX", "F. Nac: 10/09/2008"],
                shorter,
                &shorter_others
            ),
            "matched"
        );
        assert_eq!(
            check(
                &[
                    "Paciente: RIVERA, ALEX",
                    "F. Nac: 10/09/2008",
                    "Tutor: ALEX RIVERA ORTEGA",
                ],
                shorter,
                &shorter_others
            ),
            "hinted"
        );
    }

    #[test]
    fn main_patient_labels_and_clinic_values_keep_matching() {
        for lines in [
            &[
                "Cobertura: ASISTENCIA MÉDICA Nombre: ALEX RIVERA ORTEGA",
                "F. nacimiento: 14/05/1979",
            ][..],
            &[
                "Servicio: ATENCIÓN MÉDICA Nombre: ALEX RIVERA ORTEGA",
                "F. nacimiento: 14/05/1979",
            ],
            &[
                "Solicitante: PEDRO SANZ GIL, FACULTATIVO Nombre: ALEX RIVERA ORTEGA",
                "F. nacimiento: 14/05/1979",
            ],
            &[
                "Centro: CENTRO MÉDICO   Apellidos: RIVERA ORTEGA   Nombre: ALEX",
                "F. Nac: 14/05/1979",
            ],
            &["Nombre del usuario/a: ALEX RIVERA ORTEGA", "F. nacimiento: 14/05/1979"],
            &["Nombre de pila: ALEX RIVERA ORTEGA", "F. nacimiento: 14/05/1979"],
            &[
                "Nom de la patiente: RIVERA ORTEGA, ALEX",
                "Date de naissance: 14/05/1979",
            ],
        ] {
            assert_eq!(against_full_name(lines), "matched", "{lines:?}");
        }
        assert_eq!(
            against_child(&[
                "Nombre del menor: LUCÍA SANZ RIVERA",
                "Fecha de nacimiento del menor: 01/02/2015",
            ]),
            "matched"
        );
    }

    #[test]
    fn fold_strips_accents_and_ordinals() {
        assert_eq!(fold("Nº Análisis"), "no analisis");
    }

    #[test]
    fn a_clock_printed_with_another_zone_is_not_kept_as_exact() {
        for (printed, exact) in [
            ("14/09/2026 00:00", true),
            ("14/09/2026 00:00 UTC", true),
            ("14/09/2026 00:00 +00:00", true),
            ("14/09/2026 08:15      Nº muestra: LN-1", true),
            ("14/09/2026 00:00 +02:00", false),
            ("14/09/2026 00:00 +0200", false),
            ("14/09/2026 08:15 UTC+2", false),
            ("14/09/2026 08:15 GMT -05:00", false),
            ("14/09/2026 08:15 CEST", false),
        ] {
            let (at, clock) = datetime_with_clock(printed).expect("a printed date");
            assert_eq!(at.date(), d(2026, 9, 14), "{printed}");
            let expected = if exact {
                PrintedClock::Utc
            } else {
                PrintedClock::OtherZone
            };
            assert_eq!(clock, expected, "{printed}");
        }
        assert_eq!(
            datetime_with_clock("14/09/2026").map(|(_, clock)| clock),
            Some(PrintedClock::None)
        );
    }
}
