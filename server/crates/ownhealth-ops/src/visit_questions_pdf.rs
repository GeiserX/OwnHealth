//! The questions a person brings to a visit, on their own A4 sheet through the one PDF writer
//! (`ownhealth_core::pdfwrite`). The doctor summary is another document and does not know this one.
//!
//! [`Sheet`] is the whole content of the paper, letter by letter: a character the font lacks is already
//! replaced in it. The preview shows a `Sheet` and [`render`] prints one, so the two cannot differ. Every
//! question prints in full, over as many pages as it takes.

use std::cell::Cell;
use std::rc::Rc;

use ownhealth_core::langs;
use ownhealth_core::pdfwrite::{Font, PAGE_H, Writer, encode, wrap};
use serde_json::{Value, json};

use crate::summary_pdf::plain;

const SIZE: f64 = 11.0;
const LEADING: f64 = 15.0;
/// The side of the box to tick by hand, and where the text beside it starts.
const BOX: f64 = 8.0;
const INDENT: f64 = 20.0;
const GAP: f64 = 9.0;

#[derive(Clone, Copy)]
struct Labels {
    title: &'static str,
    /// Followed by the date.
    prepared: &'static str,
    notice: &'static str,
    unprintable: &'static str,
}

const LABELS: &[(&str, Labels)] = &[
    (
        "es",
        Labels {
            title: "Preguntas para la consulta",
            prepared: "Hoja preparada el",
            notice: "Preguntas elegidas de la preparación escrita para la consulta. Es información, no un diagnóstico.",
            unprintable: "Los caracteres que esta hoja no puede imprimir aparecen como ?; el registro guarda el texto original.",
        },
    ),
    (
        "en",
        Labels {
            title: "Questions for the visit",
            prepared: "Sheet prepared on",
            notice: "Questions chosen from what was written to prepare for the visit. This is information, not a diagnosis.",
            unprintable: "Characters this sheet cannot print show as ?; the record keeps the original text.",
        },
    ),
    (
        "de",
        Labels {
            title: "Fragen für den Termin",
            prepared: "Blatt erstellt am",
            notice: "Ausgewählte Fragen aus der schriftlichen Terminvorbereitung. Das ist Information, keine Diagnose.",
            unprintable: "Zeichen, die dieses Blatt nicht drucken kann, erscheinen als ?; der Eintrag behält den Originaltext.",
        },
    ),
    (
        "fr",
        Labels {
            title: "Questions pour la consultation",
            prepared: "Feuille préparée le",
            notice: "Questions choisies dans la préparation écrite de la consultation. Ceci est une information, pas un diagnostic.",
            unprintable: "Les caractères que cette feuille ne peut pas imprimer apparaissent comme ? ; le dossier garde le texte d'origine.",
        },
    ),
    (
        "ca",
        Labels {
            title: "Preguntes per a la visita",
            prepared: "Full preparat el",
            notice: "Preguntes triades de la preparació escrita per a la visita. És informació, no un diagnòstic.",
            unprintable: "Els caràcters que aquest full no pot imprimir apareixen com a ?; el registre guarda el text original.",
        },
    ),
    (
        "it",
        Labels {
            title: "Domande per la visita",
            prepared: "Foglio preparato il",
            notice: "Domande scelte dalla preparazione scritta per la visita. Sono informazioni, non una diagnosi.",
            unprintable: "I caratteri che questo foglio non può stampare compaiono come ?; il registro conserva il testo originale.",
        },
    ),
    (
        "pt",
        Labels {
            title: "Perguntas para a consulta",
            prepared: "Folha preparada em",
            notice: "Perguntas escolhidas da preparação escrita para a consulta. É informação, não um diagnóstico.",
            unprintable: "Os caracteres que esta folha não consegue imprimir aparecem como ?; o registo guarda o texto original.",
        },
    ),
];

pub fn missing_langs(languages: &[&str]) -> Vec<String> {
    langs::missing(&langs::codes(LABELS), languages)
        .into_iter()
        .map(|lang| format!("visit questions sheet has no `{lang}` text"))
        .collect()
}

/// The sheet's own words in every language, for the wording lint.
pub fn phrases() -> Value {
    langs::per_lang(|lang| {
        let l = langs::pick(LABELS, lang);
        json!([l.title, l.prepared, l.notice, l.unprintable])
    })
}

/// `s` as the font prints it, and whether a character had to become a `?`.
fn printed(s: &str) -> (String, bool) {
    let mut out = String::with_capacity(s.len());
    let mut lost = false;
    for c in plain(s).chars() {
        match encode(c.encode_utf8(&mut [0; 4])).1.pop() {
            Some(folded) => {
                lost |= folded.to.contains('?');
                out.push_str(&folded.to);
            }
            None => out.push(c),
        }
    }
    (out, lost)
}

/// Every text of the sheet, as it prints.
#[derive(Debug, Clone, PartialEq)]
pub struct Sheet {
    pub lang: &'static str,
    pub title: String,
    pub person: String,
    pub prepared: String,
    pub notice: String,
    /// Set when a name or a question holds a character that prints as `?`.
    pub unprintable: Option<String>,
    pub questions: Vec<String>,
}

impl Sheet {
    /// `date` is YYYY-MM-DD.
    pub fn new<'a>(lang: &str, person: &str, date: &str, questions: impl IntoIterator<Item = &'a str>) -> Sheet {
        let l = langs::pick(LABELS, lang);
        let (person, mut lost) = printed(person);
        let questions = questions
            .into_iter()
            .map(|q| {
                let (text, q_lost) = printed(q);
                lost |= q_lost;
                text
            })
            .collect();
        Sheet {
            lang: langs::lang_or_default(lang),
            title: l.title.into(),
            person,
            prepared: format!("{} {date}", l.prepared),
            notice: l.notice.into(),
            unprintable: lost.then(|| l.unprintable.into()),
            questions,
        }
    }

    /// The preview: the sheet's texts and how many pages they take.
    pub fn preview(&self, pages: usize) -> Value {
        json!({
            "lang": self.lang,
            "title": self.title,
            "person": self.person,
            "prepared": self.prepared,
            "notice": self.notice,
            "unprintable": self.unprintable,
            "questions": self.questions,
            "pages": pages,
        })
    }
}

fn draw(sheet: &Sheet, total: usize) -> (Vec<u8>, usize) {
    let pages = Rc::new(Cell::new(0));
    let count = pages.clone();
    // the page number first: a very long name runs off this line only, and the heading has it whole
    let running = format!("{} · {}", sheet.title, sheet.person);
    let mut w = Writer::new().on_new_page(move |w, n| {
        count.set(n);
        let left = w.left;
        let footer = format!("{n}/{} · {running}", total.max(n));
        w.text(left, 30.0, &footer, Font::Regular, 8.0);
    });
    w.paragraph(&sheet.title, Font::Bold, 16.0, 22.0);
    w.paragraph(&sheet.person, Font::Bold, SIZE, LEADING);
    w.paragraph(&sheet.prepared, Font::Regular, 9.0, 13.0);
    w.paragraph(&sheet.notice, Font::Regular, 9.0, 13.0);
    if let Some(text) = &sheet.unprintable {
        w.paragraph(text, Font::Regular, 9.0, 13.0);
    }
    w.y -= 12.0;
    let width = w.right - w.left - INDENT;
    let page = PAGE_H - w.top - w.bottom;
    for question in &sheet.questions {
        let lines = wrap(question, Font::Regular, SIZE, width);
        let height = lines.len() as f64 * LEADING;
        // a question stays on one page when a page can hold it; a longer one runs over
        w.ensure(if height <= page { height } else { 2.0 * LEADING });
        let (x0, y0) = (w.left, w.y - SIZE);
        let (x1, y1) = (x0 + BOX, y0 + BOX);
        w.polyline(&[(x0, y0), (x1, y0), (x1, y1), (x0, y1), (x0, y0)], 0.7);
        for line in &lines {
            w.ensure(LEADING);
            let (x, y) = (w.left + INDENT, w.y - SIZE);
            w.text(x, y, line, Font::Regular, SIZE);
            w.y -= LEADING;
        }
        w.y -= GAP;
    }
    (w.finish().pdf, pages.get().max(1))
}

/// The sheet as a PDF and its page count, byte-stable for the same sheet.
pub fn render(sheet: &Sheet) -> (Vec<u8>, usize) {
    // the footer's "n/m" needs m: draw once to count, then again with it (the layout is the same)
    let (_, pages) = draw(sheet, 0);
    draw(sheet, pages)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ownhealth_core::langs::LANGS;
    use ownhealth_ingest_pdf::textcheck::assert_text_layer;
    use ownhealth_ingest_pdf::textlayer::read_pdf;

    fn lines(pdf: &[u8]) -> Vec<String> {
        assert_text_layer(pdf, |_| Ok(()))
    }

    /// The paper's text without its page footers and without spaces, so a wrapped line reads as one.
    fn body(sheet: &Sheet, pdf: &[u8]) -> String {
        let footer = format!(" · {} · {}", sheet.title, sheet.person);
        lines(pdf)
            .iter()
            .filter(|l| !l.ends_with(&footer))
            .flat_map(|l| l.split_whitespace())
            .collect()
    }

    fn solid(s: &str) -> String {
        s.split_whitespace().collect()
    }

    #[test]
    fn the_paper_holds_the_sheet_and_nothing_else_in_every_language() {
        assert_eq!(missing_langs(&LANGS), Vec::<String>::new());
        assert!(!missing_langs(&["xx"]).is_empty(), "control");
        for lang in LANGS {
            let questions = ["¿Sigo con la dosis de 1.5 mg?", "Is the (old) result 50 % \\ fine?"];
            let sheet = Sheet::new(lang, "Lucía Rivera", "2026-11-07", questions);
            assert_eq!(sheet.unprintable, None, "{lang}");
            assert_eq!(sheet.questions, questions, "{lang}");
            for text in [&sheet.title, &sheet.prepared, &sheet.notice] {
                assert_eq!(&printed(text).0, text, "{lang}: a label the font lacks a letter for");
            }
            assert!(!printed(langs::pick(LABELS, lang).unprintable).1, "{lang}");
            let (pdf, pages) = render(&sheet);
            assert_eq!(pages, 1, "{lang}");
            assert_eq!(render(&sheet).0, pdf, "{lang}: two renders differ");
            let mut want = [&sheet.title, &sheet.person, &sheet.prepared, &sheet.notice]
                .map(|s| solid(s))
                .concat();
            want.extend(sheet.questions.iter().map(|q| solid(q)));
            assert_eq!(body(&sheet, &pdf), want, "{lang}");
        }
    }

    #[test]
    fn many_and_long_questions_fill_pages_and_none_is_cut() {
        // a long one keeps its words, a huge one is taller than a page
        let long = |tag: &str, n: usize| (0..n).map(|i| format!("{tag}{i:04}")).collect::<Vec<_>>().join(" ");
        let mut questions: Vec<String> = (0..120).map(|i| format!("Question q{i:03}x?")).collect();
        questions.insert(60, long("long", 150));
        questions.push(long("huge", 1500));
        questions.push("The last one, zz9?".into());
        let sheet = Sheet::new("en", "Alex Rivera", "2026-11-07", questions.iter().map(String::as_str));
        let (pdf, pages) = render(&sheet);
        assert!(pages > 4, "{pages} pages");
        let text = body(&sheet, &pdf);
        for q in &questions {
            assert_eq!(text.matches(&solid(q)).count(), 1, "{q}");
        }
        assert!(text.ends_with(&solid("The last one, zz9?")));
        let model = read_pdf(&pdf).unwrap();
        assert_eq!(model.pages.len(), pages);
        for (i, page) in model.pages.iter().enumerate() {
            let footer = format!("{}/{pages} · ", i + 1);
            assert!(page.text(true).lines().any(|l| l.starts_with(&footer)), "no {footer}");
        }
    }

    #[test]
    fn a_question_that_fits_on_a_page_is_not_split() {
        let filler: Vec<String> = (0..26).map(|i| format!("Filler {i}?")).collect();
        let whole = (0..60).map(|i| format!("whole{i:03}")).collect::<Vec<_>>().join(" ");
        for n in 20..filler.len() {
            let all = filler[..n].iter().map(String::as_str).chain([whole.as_str()]);
            let (pdf, _) = render(&Sheet::new("en", "Alex Rivera", "2026-11-07", all));
            let holding = read_pdf(&pdf)
                .unwrap()
                .pages
                .iter()
                .filter(|p| p.text(true).contains("whole"))
                .count();
            assert_eq!(holding, 1, "after {n} questions");
        }
    }

    #[test]
    fn a_character_the_font_lacks_shows_in_the_preview_as_it_prints() {
        let sheet = Sheet::new("en", "Alex Rivera", "2026-11-07", ["Is 10⁹/L high? 你", "Łódź?"]);
        assert_eq!(sheet.questions, ["Is 10^9/L high? ?", "Lódz?"]);
        let warning = sheet.unprintable.clone().unwrap_or_default();
        assert!(warning.contains("show as ?"), "{warning}");
        let text = body(&sheet, &render(&sheet).0);
        for part in sheet.questions.iter().chain([&warning]) {
            assert!(text.contains(&solid(part)), "{part}: {text}");
        }
        // a question mark someone wrote is no lost character
        assert_eq!(Sheet::new("en", "Alex", "2026-11-07", ["Why?"]).unprintable, None);
        assert!(Sheet::new("en", "你", "2026-11-07", ["Why?"]).unprintable.is_some());
        assert_eq!(sheet.preview(1)["questions"], json!(sheet.questions));
    }
}
