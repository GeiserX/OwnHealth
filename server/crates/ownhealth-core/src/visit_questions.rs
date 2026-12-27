//! The questions a person can bring to a visit: the lines of an appointment's preparation text and of
//! the visit preparation notes, both in their current version.
//!
//! A question has no row of its own. A stored version never changes, so what holds the text, the
//! version's id and the line's number name one question for good (`appointment:<id>:<line>`,
//! `note:<id>:<line>`). A correction is a new version: an id taken from the earlier one matches
//! nothing, and its text cannot print by mistake.
//!
//! Appointments are read as the care plans list reads them ([`list_appointments`] with the caller's
//! sensitive access) and notes through [`list_notes`], so a question is visible exactly when its
//! appointment or note is. [`select`] works on what those reads returned: an id of a hidden text, of a
//! withdrawn one and of none at all are the same id that is not there.

use std::collections::HashSet;

use serde_json::{Map, Value};
use sqlx::PgConnection;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::access::Permission;
use crate::care_plans::list_appointments;
use crate::error::Result;
use crate::lifecycle::VersionView;
use crate::notes::{NoteListFilter, NoteRow, appointment_versions, list_notes};

/// The kind of note whose lines are questions.
pub const NOTE_KIND: &str = "visit_prep";

const APPOINTMENT: &str = "appointment";
const NOTE: &str = "note";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub id: String,
    pub text: String,
}

/// One text that holds questions, in the order they were written.
#[derive(Debug, Clone)]
pub struct QuestionSource {
    /// `appointment` or `note`.
    pub kind: &'static str,
    pub id: String,
    pub title: Option<String>,
    /// When the appointment starts, or when the note was written.
    pub at: String,
    pub sensitivity: Vec<String>,
    pub src_id: Option<String>,
    pub questions: Vec<Question>,
}

/// `rest` without the space that ends a mark, or `None` when more of a word follows.
fn after_mark(rest: &str) -> Option<&str> {
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim_start())
}

/// `line` without the list mark it starts with (`-`, `*`, `•`, `1.`, `1)`) and the box after it (`[ ]`,
/// `[x]`): the sheet draws its own box. A mark ends in a space and a list number has at most two digits,
/// so `1.5 mg`, `-4` and `2026-11-02` stay whole.
fn without_mark(line: &str) -> &str {
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    let rest = match digits {
        0 => line.strip_prefix(['-', '*', '•']),
        1 | 2 => line[digits..].strip_prefix(['.', ')']),
        _ => None,
    };
    let Some(item) = rest.and_then(after_mark) else {
        return line;
    };
    ["[ ]", "[x]", "[X]"]
        .iter()
        .find_map(|b| item.strip_prefix(*b))
        .and_then(after_mark)
        .unwrap_or(item)
}

/// A Markdown heading (`# Labs`) names a part of the text; `#1 on my list?` is a line like any other.
fn is_heading(line: &str) -> bool {
    let level = line.bytes().take_while(|b| *b == b'#').count();
    (1..=6).contains(&level) && after_mark(&line[level..]).is_some()
}

/// Every line of `body` that holds a letter or a digit, without its list mark. A heading, a blank line
/// or a divider is no question, but it counts in the numbering.
fn questions(kind: &str, id: &str, body: &str) -> Vec<Question> {
    body.split(['\n', '\r'])
        .enumerate()
        .filter(|(_, line)| !is_heading(line.trim()))
        .filter_map(|(i, line)| {
            // composed letters: the sheet's font has é, not e with a separate accent
            let text: String = without_mark(line.trim()).nfc().collect();
            text.chars().any(char::is_alphanumeric).then(|| Question {
                id: format!("{kind}:{id}:{}", i + 1),
                text,
            })
        })
        .collect()
}

fn of_appointment(row: &Map<String, Value>) -> QuestionSource {
    let text = |k: &str| row.get(k).and_then(Value::as_str).map(str::to_string);
    let id = text("id").unwrap_or_default();
    QuestionSource {
        kind: APPOINTMENT,
        questions: questions(APPOINTMENT, &id, &text("prep").unwrap_or_default()),
        id,
        title: text("title"),
        at: text("starts_at").unwrap_or_default(),
        sensitivity: row
            .get("sensitivity")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        src_id: text("src_id"),
    }
}

fn of_note(note: NoteRow) -> QuestionSource {
    let id = note.id.to_string();
    QuestionSource {
        kind: NOTE,
        questions: questions(NOTE, &id, &note.body),
        id,
        at: note.written_at().to_rfc3339(),
        title: note.title,
        sensitivity: note.sensitivity,
        src_id: note.src_id,
    }
}

/// The questions `perm` can read: the appointments' first, latest start first, then the notes', newest
/// first. `appointment_id` keeps any version of that appointment and the notes that point at one. A text
/// with no question is left out.
pub async fn list(
    conn: &mut PgConnection,
    perm: &Permission,
    appointment_id: Option<Uuid>,
) -> Result<Vec<QuestionSource>> {
    let mut appointments = if perm.has("read:records") {
        let sensitive = perm.may_read_sensitive("read:records");
        list_appointments(&mut *conn, perm.profile.id, None, sensitive, VersionView::Current).await?
    } else {
        Vec::new()
    };
    if let Some(id) = appointment_id {
        let versions = appointment_versions(&mut *conn, perm, id).await?;
        let versions: HashSet<String> = versions.iter().map(Uuid::to_string).collect();
        appointments.retain(|row| {
            row.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| versions.contains(id))
        });
    }
    let filter = NoteListFilter {
        kind: Some(NOTE_KIND.into()),
        appointment_id,
        ..NoteListFilter::default()
    };
    let notes = list_notes(conn, perm, &filter).await?;
    Ok(appointments
        .iter()
        .map(of_appointment)
        .chain(notes.into_iter().map(of_note))
        .filter(|s| !s.questions.is_empty())
        .collect())
}

/// The questions of `sources` that `ids` name, each once and in the order of `sources`. `None` when an
/// id names none of them; the answer does not say which.
pub fn select(sources: Vec<QuestionSource>, ids: &[String]) -> Option<Vec<QuestionSource>> {
    let mut wanted: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let mut out = Vec::new();
    for mut s in sources {
        s.questions.retain(|q| wanted.remove(q.id.as_str()));
        if !s.questions.is_empty() {
            out.push(s);
        }
    }
    wanted.is_empty().then_some(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn source(kind: &'static str, n: u128, body: &str) -> QuestionSource {
        let id = Uuid::from_u128(n).to_string();
        QuestionSource {
            kind,
            questions: questions(kind, &id, body),
            id,
            title: None,
            at: String::new(),
            sensitivity: Vec::new(),
            src_id: None,
        }
    }

    fn note(n: u128, body: &str) -> QuestionSource {
        source(NOTE, n, body)
    }

    fn texts(notes: &[QuestionSource]) -> Vec<&str> {
        notes
            .iter()
            .flat_map(|n| n.questions.iter().map(|q| q.text.as_str()))
            .collect()
    }

    #[test]
    fn each_written_line_is_one_question_named_by_its_line() {
        let n = note(
            1,
            "- First?\r\n\n---\n* Second: 1.5 mg?\n  • ¿Tercera?\n-4 degrees?\ncafe\u{301}?",
        );
        assert_eq!(
            texts(std::slice::from_ref(&n)),
            ["First?", "Second: 1.5 mg?", "¿Tercera?", "-4 degrees?", "café?"]
        );
        let mut ids: Vec<&str> = n.questions.iter().map(|q| q.id.as_str()).collect();
        // "\r\n" ends a line and leaves an empty one behind it
        assert_eq!(ids[0], format!("note:{}:1", n.id));
        assert_eq!(ids[1], format!("note:{}:5", n.id));
        ids.dedup();
        assert_eq!(ids.len(), 5);
        assert!(note(1, " \n---\n- \n").questions.is_empty());
    }

    #[test]
    fn a_list_mark_goes_and_a_value_keeps_its_number() {
        let one = |line: &str| texts(&[note(1, line)]).concat();
        for mark in [
            "-", "*", "•", "1.", "1)", "12.", "- [ ]", "- [x]", "- [X]", "* [ ]", "1. [ ]", "-\t[ ]",
        ] {
            assert_eq!(one(&format!("  {mark} Adjust dose?")), "Adjust dose?", "{mark}");
            assert_eq!(one(mark), "", "{mark} alone is no question");
        }
        for whole in [
            "1.5 mg?",
            "2026-11-02 result?",
            "140. Too high?",
            "-4 degrees?",
            "[x]ylitol?",
            "**Bold?**",
            "#1 on my list?",
            "1.ª dosis?",
        ] {
            assert_eq!(one(whole), whole);
            // one mark goes, the value behind it stays
            assert_eq!(one(&format!("- {whole}")), whole);
        }
        // a box is a mark only behind a list mark
        assert_eq!(one("[x] marks the spot?"), "[x] marks the spot?");
        assert_eq!(one("- [link] or [x]?"), "[link] or [x]?");
    }

    #[test]
    fn a_heading_is_no_question_and_still_counts_as_a_line() {
        let n = note(1, "# Labs\nFerritin?\n###### Dose\n  ## Sleep\n#\n1.5 mg?");
        assert_eq!(texts(std::slice::from_ref(&n)), ["Ferritin?", "1.5 mg?"]);
        assert_eq!(n.questions[1].id, format!("note:{}:6", n.id));
    }

    #[test]
    fn an_appointment_and_a_note_name_their_questions_apart() {
        let row = serde_json::json!({
            "id": Uuid::from_u128(1).to_string(), "title": "Review", "starts_at": "2030-02-12T09:30:00+00:00",
            "prep": "- Ferritin?\n- Dose?", "sensitivity": ["mental_health"], "src_id": "src-1",
        });
        let appointment = of_appointment(row.as_object().unwrap());
        assert_eq!(appointment.title.as_deref(), Some("Review"));
        assert_eq!(appointment.at, "2030-02-12T09:30:00+00:00");
        assert_eq!(appointment.sensitivity, ["mental_health"]);
        assert_eq!(appointment.src_id.as_deref(), Some("src-1"));
        // the same words under the same row id: still two questions
        let both = vec![appointment, note(1, "Ferritin?")];
        let ids = [both[1].questions[0].id.clone(), both[0].questions[0].id.clone()];
        assert_ne!(ids[0], ids[1]);
        assert_eq!(texts(&select(both, &ids).unwrap()), ["Ferritin?", "Ferritin?"]);
        // no preparation text, no question
        let bare = serde_json::json!({"id": "x", "prep": null});
        assert!(of_appointment(bare.as_object().unwrap()).questions.is_empty());
    }

    #[test]
    fn a_selection_keeps_the_written_order_and_takes_each_question_once() {
        let notes = vec![note(1, "A1\nA2\nA3"), note(2, "B1\nA1")];
        let id = |n: usize, q: usize| notes[n].questions[q].id.clone();
        let ids = [id(1, 0), id(0, 2), id(0, 0), id(0, 2)];
        let picked = select(notes.clone(), &ids).unwrap();
        assert_eq!(texts(&picked), ["A1", "A3", "B1"]);
        // two questions with the same words are two questions
        let picked = select(notes.clone(), &[id(0, 0), id(1, 1)]).unwrap();
        assert_eq!(texts(&picked), ["A1", "A1"]);
        // a note nothing was picked from is not named
        assert_eq!(select(notes.clone(), &[id(1, 0)]).unwrap().len(), 1);
    }

    #[test]
    fn one_id_that_is_not_there_refuses_the_whole_selection() {
        let notes = vec![note(1, "A1\n\nA2")];
        let good = notes[0].questions[0].id.clone();
        assert!(select(notes.clone(), std::slice::from_ref(&good)).is_some(), "control");
        let blank_line = format!("note:{}:2", notes[0].id);
        let other_note = format!("note:{}:1", Uuid::from_u128(9));
        // the same row id and line under the other kind
        let other_kind = good.replace("note:", "appointment:");
        for bad in [blank_line, other_note, other_kind, "not an id".into(), String::new()] {
            assert!(select(notes.clone(), &[good.clone(), bad.clone()]).is_none(), "{bad:?}");
        }
    }
}
