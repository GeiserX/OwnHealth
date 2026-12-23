//! Lane I: `api/timeline.py`. One dated list of what happened, built from the facts already in the
//! store.
//!
//! ```text
//! GET /api/profiles/{p}/timeline   ?types=lab,visit&from=YYYY-MM-DD&to=YYYY-MM-DD&as_of=YYYY-MM-DD&lang=en
//! ```
//!
//! Lab draws (one event per report, not per value), medication starts and stops, diagnoses, vaccines,
//! visits, procedures, non-lab documents, imaging studies (one per study, with its linked report and
//! the path that opens the viewer) and genome imports. Only current facts;
//! sensitive rows only with `read:sensitive`; each event type only with the scope that guards its
//! facts. Every fact event cites a `src`; a document event names its document, and its filename goes
//! out as untrusted text.
//!
//! `spans` is the bars lane: one row per condition from onset to abatement, and one row per medicine
//! (grouped by ingredient, else name) with one segment per course. A segment has the annotation shape
//! of the biomarker chart, `{date, end, label}`, plus its source. An undated medication end has
//! `end: null` and `end_unknown: true`. `as_of` is the displayed day (default: the server's today).
//! A medicine row is named after its latest course started by that day. Medication events after it are planned.

use std::collections::{BTreeSet, HashMap};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use chrono::NaiveDate;
use ownhealth_core::Runtime;
use ownhealth_core::access::Permission;
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::documents::{record_document_sql, scope_for, sensitive_document_sql};
use ownhealth_core::issuer::{self, DocIssuer, document_issuers};
use ownhealth_core::pyjson::py_date;
use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{AssertSqlSafe, PgConnection, Row};
use uuid::Uuid;

use crate::Caller;
use crate::error::ApiError;
use crate::routes::auth::{Fail, R};
use crate::validate::{Errors, Params, param};

pub fn router() -> Router<Runtime> {
    Router::new().route("/profiles/{p}/timeline", get(timeline))
}

const TYPES: [&str; 9] = [
    "lab",
    "visit",
    "imaging",
    "diagnosis",
    "medication",
    "vaccine",
    "genome",
    "procedure",
    "document",
];

fn scope(t: &str) -> &'static str {
    match t {
        "lab" => "read:labs",
        "genome" => "read:genome",
        _ => "read:records",
    }
}

/// The words of one language.
struct Words {
    draw: &'static str,
    draw1: &'static str,
    flagged: &'static str,
    flagged1: &'static str,
    started: &'static str,
    stopped: &'static str,
    planned_start: &'static str,
    planned_end: &'static str,
    genome: &'static str,
    visit: &'static str,
    /// The title of a study whose disc names neither a description nor a modality.
    imaging: &'static str,
    /// A document type (`document.doc_type`) as a title; any other type is `document`.
    doc_types: &'static [(&'static str, &'static str)],
    document: &'static str,
    /// Stored status words (condition verification and clinical status, medication status) in this language.
    enums: &'static [(&'static str, &'static str)],
    /// The end date of a diagnosis, and a resolved diagnosis whose end date is unknown.
    ended_on: &'static str,
    resolved_undated: &'static str,
    recorded_on: &'static str,
}

const EN: Words = Words {
    draw: "Lab report · {n} results",
    draw1: "Lab report · 1 result",
    flagged: "{n} flagged by the lab",
    flagged1: "1 flagged by the lab",
    started: "{name} started",
    stopped: "{name} stopped",
    planned_start: "Planned start of {name}",
    planned_end: "Planned end of {name}",
    genome: "Genome facts imported",
    visit: "Visit",
    imaging: "Imaging study",
    doc_types: &[
        ("discharge", "Discharge report"),
        ("imaging_report", "Imaging report"),
        ("prescription", "Prescription"),
        ("ecg", "ECG"),
    ],
    document: "Document",
    enums: &[
        ("resolved", "resolved"),
        ("recurrence", "recurrence"),
        ("relapse", "relapse"),
        ("confirmed", "confirmed"),
        ("doctor-confirmed", "confirmed by a doctor"),
        ("provisional", "suspected, not confirmed"),
        ("unconfirmed", "suspected, not confirmed"),
        ("on-hold", "paused"),
        ("entered-in-error", "entered in error"),
        ("remission", "in remission"),
    ],
    ended_on: "ended on {date}",
    resolved_undated: "resolved, date unknown",
    recorded_on: "recorded on {date}",
};

const ES: Words = Words {
    draw: "Analítica · {n} resultados",
    draw1: "Analítica · 1 resultado",
    flagged: "{n} marcados por el laboratorio",
    flagged1: "1 marcado por el laboratorio",
    started: "Inicio de {name}",
    stopped: "Fin de {name}",
    planned_start: "Inicio previsto de {name}",
    planned_end: "Fin previsto de {name}",
    genome: "Datos genómicos importados",
    visit: "Visita médica",
    imaging: "Estudio de imagen",
    doc_types: &[
        ("discharge", "Informe de alta"),
        ("imaging_report", "Informe de imagen"),
        ("prescription", "Receta"),
        ("ecg", "Electrocardiograma"),
    ],
    document: "Documento",
    enums: &[
        ("resolved", "resuelto"),
        ("recurrence", "recurrente"),
        ("relapse", "recaída"),
        ("confirmed", "confirmado"),
        ("doctor-confirmed", "confirmado por un médico"),
        ("provisional", "sospecha, sin confirmar"),
        ("unconfirmed", "sospecha, sin confirmar"),
        ("differential", "diferencial"),
        ("refuted", "descartado"),
        ("entered-in-error", "registrado por error"),
        ("active", "activo"),
        ("paused", "en pausa"),
        ("on-hold", "en pausa"),
        ("stopped", "terminado"),
        ("completed", "completado"),
        ("intended", "previsto"),
        ("inactive", "inactivo"),
        ("remission", "en remisión"),
    ],
    ended_on: "finalizó el {date}",
    resolved_undated: "resuelto, fecha desconocida",
    recorded_on: "registrado el {date}",
};

const DE: Words = Words {
    draw: "Laborbefund · {n} Ergebnisse",
    draw1: "Laborbefund · 1 Ergebnis",
    flagged: "{n} vom Labor markiert",
    flagged1: "1 vom Labor markiert",
    started: "Beginn von {name}",
    stopped: "Ende von {name}",
    planned_start: "Geplanter Beginn von {name}",
    planned_end: "Geplantes Ende von {name}",
    genome: "Genomdaten importiert",
    visit: "Arztbesuch",
    imaging: "Bildgebende Untersuchung",
    doc_types: &[
        ("discharge", "Entlassungsbericht"),
        ("imaging_report", "Befundbericht der Bildgebung"),
        ("prescription", "Rezept"),
        ("ecg", "EKG"),
    ],
    document: "Dokument",
    enums: &[
        ("resolved", "abgeklungen"),
        ("recurrence", "wieder aufgetreten"),
        ("relapse", "Rückfall"),
        ("confirmed", "bestätigt"),
        ("doctor-confirmed", "ärztlich bestätigt"),
        ("provisional", "vermutet, nicht bestätigt"),
        ("unconfirmed", "vermutet, nicht bestätigt"),
        ("differential", "Differenzialdiagnose"),
        ("refuted", "ausgeschlossen"),
        ("entered-in-error", "irrtümlich erfasst"),
        ("active", "aktiv"),
        ("paused", "pausiert"),
        ("on-hold", "pausiert"),
        ("stopped", "beendet"),
        ("completed", "abgeschlossen"),
        ("intended", "geplant"),
        ("inactive", "inaktiv"),
        ("remission", "in Remission"),
    ],
    ended_on: "beendet am {date}",
    resolved_undated: "abgeklungen, Datum unbekannt",
    recorded_on: "erfasst am {date}",
};

const FR: Words = Words {
    draw: "Analyses · {n} résultats",
    draw1: "Analyses · 1 résultat",
    flagged: "{n} signalés par le laboratoire",
    flagged1: "1 signalé par le laboratoire",
    started: "Début de {name}",
    stopped: "Fin de {name}",
    planned_start: "Début prévu de {name}",
    planned_end: "Fin prévue de {name}",
    genome: "Données génomiques importées",
    visit: "Consultation médicale",
    imaging: "Examen d'imagerie",
    doc_types: &[
        ("discharge", "Compte rendu de sortie"),
        ("imaging_report", "Compte rendu d'imagerie"),
        ("prescription", "Ordonnance"),
        ("ecg", "ECG"),
    ],
    document: "Document",
    enums: &[
        ("resolved", "résolu"),
        ("recurrence", "récidive"),
        ("relapse", "rechute"),
        ("confirmed", "confirmé"),
        ("doctor-confirmed", "confirmé par un médecin"),
        ("provisional", "soupçon, non confirmé"),
        ("unconfirmed", "soupçon, non confirmé"),
        ("differential", "différentiel"),
        ("refuted", "écarté"),
        ("entered-in-error", "saisi par erreur"),
        ("active", "actif"),
        ("paused", "en pause"),
        ("on-hold", "en pause"),
        ("stopped", "terminé"),
        ("completed", "terminé"),
        ("intended", "prévu"),
        ("inactive", "inactif"),
        ("remission", "en rémission"),
    ],
    ended_on: "fin le {date}",
    resolved_undated: "résolu, date inconnue",
    recorded_on: "enregistré le {date}",
};

const CA: Words = Words {
    draw: "Analítica · {n} resultats",
    draw1: "Analítica · 1 resultat",
    flagged: "{n} marcats pel laboratori",
    flagged1: "1 marcat pel laboratori",
    started: "Inici de {name}",
    stopped: "Fi de {name}",
    planned_start: "Inici previst de {name}",
    planned_end: "Fi prevista de {name}",
    genome: "Dades genòmiques importades",
    visit: "Visita mèdica",
    imaging: "Estudi d'imatge",
    doc_types: &[
        ("discharge", "Informe d'alta"),
        ("imaging_report", "Informe d'imatge"),
        ("prescription", "Recepta"),
        ("ecg", "Electrocardiograma"),
    ],
    document: "Document",
    enums: &[
        ("resolved", "resolt"),
        ("recurrence", "recurrència"),
        ("relapse", "recaiguda"),
        ("confirmed", "confirmat"),
        ("doctor-confirmed", "confirmat per un metge"),
        ("provisional", "sospita, sense confirmar"),
        ("unconfirmed", "sospita, sense confirmar"),
        ("differential", "diferencial"),
        ("refuted", "descartat"),
        ("entered-in-error", "registrat per error"),
        ("active", "actiu"),
        ("paused", "en pausa"),
        ("on-hold", "en pausa"),
        ("stopped", "acabat"),
        ("completed", "completat"),
        ("intended", "previst"),
        ("inactive", "inactiu"),
        ("remission", "en remissió"),
    ],
    ended_on: "va acabar el {date}",
    resolved_undated: "resolt, data desconeguda",
    recorded_on: "registrat el {date}",
};

const IT: Words = Words {
    draw: "Esami di laboratorio · {n} risultati",
    draw1: "Esami di laboratorio · 1 risultato",
    flagged: "{n} segnalati dal laboratorio",
    flagged1: "1 segnalato dal laboratorio",
    started: "Inizio di {name}",
    stopped: "Fine di {name}",
    planned_start: "Inizio previsto di {name}",
    planned_end: "Fine prevista di {name}",
    genome: "Dati genomici importati",
    visit: "Visita medica",
    imaging: "Esame di diagnostica per immagini",
    doc_types: &[
        ("discharge", "Lettera di dimissione"),
        ("imaging_report", "Referto di diagnostica per immagini"),
        ("prescription", "Ricetta"),
        ("ecg", "ECG"),
    ],
    document: "Documento",
    enums: &[
        ("resolved", "risolto"),
        ("recurrence", "ricorrente"),
        ("relapse", "recidiva"),
        ("confirmed", "confermato"),
        ("doctor-confirmed", "confermato da un medico"),
        ("provisional", "sospetto, non confermato"),
        ("unconfirmed", "sospetto, non confermato"),
        ("differential", "differenziale"),
        ("refuted", "escluso"),
        ("entered-in-error", "inserito per errore"),
        ("active", "attivo"),
        ("paused", "in pausa"),
        ("on-hold", "in pausa"),
        ("stopped", "terminato"),
        ("completed", "completato"),
        ("intended", "previsto"),
        ("inactive", "inattivo"),
        ("remission", "in remissione"),
    ],
    ended_on: "terminato il {date}",
    resolved_undated: "risolto, data sconosciuta",
    recorded_on: "registrato il {date}",
};

const PT: Words = Words {
    draw: "Análises · {n} resultados",
    draw1: "Análises · 1 resultado",
    flagged: "{n} assinalados pelo laboratório",
    flagged1: "1 assinalado pelo laboratório",
    started: "Início de {name}",
    stopped: "Fim de {name}",
    planned_start: "Início previsto de {name}",
    planned_end: "Fim previsto de {name}",
    genome: "Dados genómicos importados",
    visit: "Visita médica",
    imaging: "Exame de imagem",
    doc_types: &[
        ("discharge", "Relatório de alta"),
        ("imaging_report", "Relatório de imagem"),
        ("prescription", "Receita"),
        ("ecg", "Eletrocardiograma"),
    ],
    document: "Documento",
    enums: &[
        ("resolved", "resolvido"),
        ("recurrence", "recorrência"),
        ("relapse", "recidiva"),
        ("confirmed", "confirmado"),
        ("doctor-confirmed", "confirmado por um médico"),
        ("provisional", "suspeita, sem confirmação"),
        ("unconfirmed", "suspeita, sem confirmação"),
        ("differential", "diferencial"),
        ("refuted", "excluído"),
        ("entered-in-error", "registado por erro"),
        ("active", "ativo"),
        ("paused", "em pausa"),
        ("on-hold", "em pausa"),
        ("stopped", "terminado"),
        ("completed", "concluído"),
        ("intended", "previsto"),
        ("inactive", "inativo"),
        ("remission", "em remissão"),
    ],
    ended_on: "terminou em {date}",
    resolved_undated: "resolvido, data desconhecida",
    recorded_on: "registado em {date}",
};

/// The words of every registry language, read with `langs::pick`.
const WORDS: &[(&str, &Words)] = &[
    ("es", &ES),
    ("en", &EN),
    ("de", &DE),
    ("fr", &FR),
    ("ca", &CA),
    ("it", &IT),
    ("pt", &PT),
];

/// The registry languages the timeline's words lack (`tests/langs.rs`).
pub fn missing_langs(langs: &[&str]) -> Vec<String> {
    ownhealth_core::langs::missing(&ownhealth_core::langs::codes(WORDS), langs)
        .into_iter()
        .map(|l| format!("timeline words have no `{l}` table"))
        .collect()
}

impl Words {
    /// A stored status word in this language; any other text stays as it is.
    fn word(&self, v: Option<String>) -> Option<String> {
        v.map(|v| match self.enums.iter().find(|(k, _)| *k == v) {
            Some((_, w)) => (*w).to_string(),
            None => v,
        })
    }
}

/// Every fixed phrase the timeline writes, in every language, for the wording gate (`wording_all.rs`).
pub fn phrases() -> Value {
    let one = |w: &Words| {
        let mut v = vec![
            w.draw,
            w.draw1,
            w.flagged,
            w.flagged1,
            w.started,
            w.stopped,
            w.planned_start,
            w.planned_end,
            w.genome,
            w.visit,
            w.imaging,
            w.document,
            w.ended_on,
            w.resolved_undated,
            w.recorded_on,
        ];
        v.extend(w.doc_types.iter().map(|(_, t)| *t));
        v.extend(w.enums.iter().map(|(_, t)| *t));
        v
    };
    WORDS
        .iter()
        .map(|(l, w)| (l.to_string(), json!(one(w))))
        .collect::<serde_json::Map<String, Value>>()
        .into()
}

/// What is true now on a clinical table aliased `a`: current, not superseded, sensitive only if allowed.
fn live(a: &str, include_sensitive: bool) -> String {
    let sql = format!("{a}.status = 'current' and {a}.superseded_at is null");
    if include_sensitive {
        sql
    } else {
        format!("{sql} and cardinality({a}.sensitivity) = 0")
    }
}

/// `" · ".join(x for x in parts if x)`.
fn joined(parts: &[Option<String>]) -> String {
    parts
        .iter()
        .filter_map(|p| p.as_deref().filter(|s| !s.is_empty()))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// `ICD10 E78.0`: the code system upper-cased and the code, when both are recorded.
fn coded(r: &PgRow) -> R<Option<String>> {
    Ok(match (text(r, "code_system")?, text(r, "code")?) {
        (Some(sys), Some(code)) if !sys.is_empty() && !code.is_empty() => {
            Some(format!("{} {code}", sys.to_uppercase()))
        }
        _ => None,
    })
}

struct Event {
    date: String,
    kind: &'static str,
    title: String,
    /// Breaks ties between equal (date, type, title), so the same request gives the same bytes.
    tie: String,
    json: Value,
    /// The documents whose issuer the event names as its provider, resolved once the answer's events
    /// are chosen ([`show_issuers`]).
    issuer: Option<Issued>,
}

/// The provider of an event: the issuer of the first of its documents, in document order, that names
/// one the reader may see (a draw can stand on several documents, and one may name no issuer), and
/// the rest of the detail that follows it.
struct Issued {
    issuers: Vec<DocIssuer>,
    rest: Option<String>,
}

/// The provider of every event that names a document's issuer, as `perm` may see it, and the detail
/// that leads with it. Only the events the answer returns come here, after the from/to window and the
/// reports folded into their studies: a shown issuer counts as a read of its document's scope, and
/// through emergency access as a use of it, so an event left out must record nothing.
fn show_issuers(perm: &Permission, items: &mut [Event]) {
    for e in items {
        let Some(issued) = &e.issuer else { continue };
        // only the issuer shown counts as a read: one with no provider or out of scope records nothing
        let provider = issued.issuers.iter().find_map(|i| i.shown(perm)).map(String::from);
        let detail = joined(&[provider.clone(), issued.rest.clone()]);
        e.json["detail"] = json!(Some(detail).filter(|d| !d.is_empty()));
        e.json["provider"] = json!(provider);
    }
}

fn event(
    day: Option<NaiveDate>,
    kind: &'static str,
    title: String,
    detail: Option<String>,
    src: Option<String>,
    provider: Option<String>,
) -> Option<Event> {
    let date = py_date(&day?);
    let tie = src.clone().unwrap_or_default();
    let json = json!({
        "date": date,
        "type": kind,
        "title": title,
        "detail": detail.filter(|d| !d.is_empty()),
        "country": null, // not recorded per fact in v0.1
        "flags": [],
        "src": src,
        // filled from the source as the reader may see it ([`shown_labels`])
        "src_label": null,
        "provider": provider,
    });
    Some(Event {
        date,
        kind,
        title,
        tie,
        json,
        issuer: None,
    })
}

fn text(r: &PgRow, col: &str) -> R<Option<String>> {
    Ok(r.try_get::<Option<String>, _>(col)?)
}

fn day(r: &PgRow, col: &str) -> R<Option<NaiveDate>> {
    Ok(r.try_get::<Option<NaiveDate>, _>(col)?)
}

async fn rows(conn: &mut PgConnection, sql: &str, pid: Uuid) -> R<Vec<PgRow>> {
    Ok(sqlx::query(AssertSqlSafe(sql)).bind(pid).fetch_all(conn).await?)
}

/// What says which flag a reader is shown of a result: the stored flag, its printed range, basis and
/// printed flag, and its date.
type FlaggedRange = (
    Option<String>,
    Option<String>,
    Option<ownhealth_normalize::RefBasis>,
    Option<String>,
    NaiveDate,
);

async fn labs(
    conn: &mut PgConnection,
    pid: Uuid,
    sens: bool,
    sex_at_birth: Option<&str>,
    t: &Words,
) -> R<Vec<Option<Event>>> {
    // One event per draw: report_key when the importer set it, else the document, else the day. The
    // draw's lab is its report's issuer, shown only with the report's own scope ([`show_issuers`]).
    // A result a band for pregnancy could judge is unassessed for a reader without read:sensitive
    // (issue 432), so it is never counted as flagged, pregnant or not. For any other reader it is
    // unassessed on a date a recorded pregnancy covers, but for the flag its source sent (issue 517).
    // That flag counts even where the general range stored another one.
    let flag = "o.interpretation in ('L', 'H', 'LL', 'HH', 'A')";
    let sql = format!(
        "select min(o.effective_at)::date as day, count(*) as n, \
         coalesce(jsonb_agg(jsonb_build_array(o.interpretation, o.printed_ref_range, nullif(o.ref_basis, 'null'), o.printed_flag, \
                  coalesce(o.effective_date, (o.effective_at at time zone 'UTC')::date))) \
                  filter (where {flag} or o.printed_flag is not null), '[]') as flags, \
         array_agg(distinct o.document_id order by o.document_id) filter (where o.document_id is not null) as docs, \
         min(o.src_id) as src \
         from observation o \
         where o.profile_id = $1 and o.category = 'laboratory' and {} \
         group by coalesce(o.report_key, o.document_id::text, o.effective_at::date::text)",
        live("o", sens)
    );
    let pregnant = if sens {
        ownhealth_normalize::PregnantDays::load(&mut *conn, pid, None).await?
    } else {
        ownhealth_normalize::PregnantDays::default()
    };
    let found = sqlx::query(AssertSqlSafe(sql)).bind(pid).fetch_all(&mut *conn).await?;
    let docs: Vec<Uuid> = found
        .iter()
        .map(|r| r.try_get::<Option<Vec<Uuid>>, _>("docs"))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    let issuers = document_issuers(conn, &docs).await?;
    let mut out = Vec::new();
    for r in found {
        let n: i64 = r.try_get("n")?;
        let flags: sqlx::types::Json<Vec<FlaggedRange>> = r.try_get("flags")?;
        let flagged = flags
            .iter()
            .filter(|(stored, range, basis, printed_flag, day)| {
                let banded =
                    ownhealth_normalize::pregnancy_band_could_judge(range.as_deref(), basis.as_ref(), sex_at_birth);
                let shown = match (banded, sens) {
                    (true, false) => None,
                    (true, true) if pregnant.covers(*day) => {
                        ownhealth_normalize::unjudged_flag(basis.as_ref(), printed_flag.as_deref())
                    }
                    _ => stored.clone(),
                };
                matches!(shown.as_deref(), Some("L" | "H" | "LL" | "HH" | "A"))
            })
            .count();
        let docs: Vec<Uuid> = r.try_get::<Option<Vec<Uuid>>, _>("docs")?.unwrap_or_default();
        let flagged_text = match flagged {
            0 => None,
            1 => Some(t.flagged1.to_string()),
            n => Some(t.flagged.replace("{n}", &n.to_string())),
        };
        let detail = joined(std::slice::from_ref(&flagged_text));
        let title = if n == 1 {
            t.draw1.to_string()
        } else {
            t.draw.replace("{n}", &n.to_string())
        };
        let mut e = event(day(&r, "day")?, "lab", title, Some(detail), text(&r, "src")?, None);
        let draw_issuers: Vec<DocIssuer> = docs.iter().filter_map(|d| issuers.get(d).cloned()).collect();
        if let Some(e) = e.as_mut()
            && !draw_issuers.is_empty()
        {
            e.issuer = Some(Issued {
                issuers: draw_issuers,
                rest: flagged_text,
            });
        }
        out.push(e);
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
async fn records(
    conn: &mut PgConnection,
    pid: Uuid,
    sens: bool,
    t: &Words,
    want: &BTreeSet<&str>,
    viewer: Option<&str>,
    today: NaiveDate,
) -> R<Vec<Option<Event>>> {
    let mut out = Vec::new();
    if want.contains("medication") {
        let sql = format!(
            "select m.name, m.strength, m.started, m.stopped, m.reason_text, m.dose_text, m.src_id \
             from medication_statement m join src s on s.id = m.src_id where m.profile_id = $1 and {}",
            live("m", sens)
        );
        for r in rows(conn, &sql, pid).await? {
            let name = [text(&r, "name")?, text(&r, "strength")?]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let src = text(&r, "src_id")?;
            let started = day(&r, "started")?;
            let stopped = day(&r, "stopped")?;
            let start_title = if started.is_some_and(|d| d > today) {
                t.planned_start
            } else {
                t.started
            };
            let end_title = if stopped.is_some_and(|d| d > today) {
                t.planned_end
            } else {
                t.stopped
            };
            out.push(event(
                started,
                "medication",
                start_title.replace("{name}", &name),
                text(&r, "dose_text")?,
                src.clone(),
                None,
            ));
            out.push(event(
                stopped,
                "medication",
                end_title.replace("{name}", &name),
                t.word(text(&r, "reason_text")?),
                src,
                None,
            ));
        }
    }
    if want.contains("diagnosis") {
        let sql = format!(
            "select c.text, c.code_system, c.code, coalesce(c.onset, c.effective_at::date) as day, \
             c.recorded_at::date as recorded_day, \
             c.verification_status, c.clinical_status, c.abatement, c.src_id, s.doctor_confirmed from condition c \
             join src s on s.id = c.src_id where c.profile_id = $1 and {}",
            live("c", sens)
        );
        for r in rows(conn, &sql, pid).await? {
            // a diagnosis that is over says so, and says when the day it ended is not known
            let status = text(&r, "clinical_status")?;
            let end = day(&r, "abatement")?;
            let clinical = match (end, status.as_deref()) {
                (Some(_), _) | (None, Some("inactive" | "remission" | "recurrence" | "relapse")) => t.word(status),
                (None, Some("resolved")) => Some(t.resolved_undated.to_string()),
                _ => None,
            };
            let end_label = end.map(|date| t.ended_on.replace("{date}", &py_date(&date)));
            // Place an undated diagnosis on the day it was recorded and name that date as such.
            let date = day(&r, "day")?;
            let recorded = day(&r, "recorded_day")?;
            let date_label = match (date, recorded) {
                (None, Some(day)) => Some(t.recorded_on.replace("{date}", &py_date(&day))),
                _ => None,
            };
            let mut verification = text(&r, "verification_status")?;
            if verification.as_deref() == Some("confirmed") && r.try_get::<bool, _>("doctor_confirmed")? {
                verification = Some("doctor-confirmed".to_string());
            }
            let detail = joined(&[coded(&r)?, t.word(verification), clinical, end_label, date_label]);
            out.push(event(
                date.or(recorded),
                "diagnosis",
                text(&r, "text")?.unwrap_or_default(),
                Some(detail),
                text(&r, "src_id")?,
                None,
            ));
        }
    }
    if want.contains("vaccine") {
        let sql = format!(
            "select i.vaccine, coalesce(i.occurred, i.effective_at::date) as day, i.dose_number, i.lot, \
             i.src_id from immunization i join src s on s.id = i.src_id where i.profile_id = $1 and {}",
            live("i", sens)
        );
        for r in rows(conn, &sql, pid).await? {
            let dose: Option<i32> = r.try_get("dose_number")?;
            let dose = dose
                .filter(|d| ownhealth_core::records::valid_dose_number(i64::from(*d)))
                .map(|d| format!("#{d}"));
            let detail = joined(&[dose, text(&r, "lot")?]);
            out.push(event(
                day(&r, "day")?,
                "vaccine",
                text(&r, "vaccine")?.unwrap_or_default(),
                Some(detail),
                text(&r, "src_id")?,
                None,
            ));
        }
    }
    if want.contains("visit") {
        let sql = format!(
            "select e.class, e.provider_name, e.reason_text, coalesce(e.period_start, e.effective_at)::date as day, \
             e.src_id from encounter e join src s on s.id = e.src_id where e.profile_id = $1 and {}",
            live("e", sens)
        );
        for r in rows(conn, &sql, pid).await? {
            let title = joined(&[Some(t.visit.to_string()), text(&r, "reason_text")?]);
            let provider = text(&r, "provider_name")?;
            out.push(event(
                day(&r, "day")?,
                "visit",
                title,
                provider.clone(),
                text(&r, "src_id")?,
                provider,
            ));
        }
    }
    if want.contains("procedure") {
        let sql = format!(
            "select p.text, p.code_system, p.code, coalesce(p.performed, p.effective_at::date) as day, p.src_id \
             from procedure p join src s on s.id = p.src_id where p.profile_id = $1 and {}",
            live("p", sens)
        );
        for r in rows(conn, &sql, pid).await? {
            out.push(event(
                day(&r, "day")?,
                "procedure",
                text(&r, "text")?.unwrap_or_default(),
                coded(&r)?,
                text(&r, "src_id")?,
                None,
            ));
        }
    }
    if want.contains("document") {
        out.extend(documents(conn, pid, sens, t).await?);
    }
    if want.contains("imaging") {
        out.extend(imaging(conn, pid, sens, t, viewer).await?);
    }
    Ok(out)
}

/// The documents a timeline shows (`d`): active, part of the record, sensitive only if allowed.
fn shown_document_sql(sens: bool) -> String {
    let hide = if sens {
        String::new()
    } else {
        format!(" and not {}", sensitive_document_sql("d.id"))
    };
    format!("d.status = 'active' and {}{hide}", record_document_sql("d"))
}

/// One event per current study (slice 42). It names the study (`study_id`, `study_instance_uid`), the
/// series and instances Orthanc holds, and the report the import linked to it (`report_document_id`,
/// while that report is a document this reader sees on the timeline; it is then no document event of its
/// own, see `fold_reports`). `viewer_open` is the path to POST for a viewer link (imaging_proxy.rs): null
/// while Orthanc holds no study for it, or when the reader's own grant lacks read:records (emergency
/// access reads the record but never opens the viewer). A disc may name no StudyDate (DICOM type 2):
/// `study_date` is then null and the event sits on its report's day, else on the day it was recorded,
/// so every current study is listed.
async fn imaging(
    conn: &mut PgConnection,
    pid: Uuid,
    sens: bool,
    t: &Words,
    viewer: Option<&str>,
) -> R<Vec<Option<Event>>> {
    let sql = format!(
        "select i.id, i.study_instance_uid, i.orthanc_id, i.modality, i.description, i.study_date, \
         coalesce(i.study_date, r.day, i.recorded_at::date) as day, \
         (i.fhir->>'numberOfSeries')::int as series, (i.fhir->>'numberOfInstances')::int as instances, \
         r.id as report, i.src_id \
         from imaging_study i join src s on s.id = i.src_id \
         left join lateral (select d.id, coalesce(d.collected_at, d.reported_at)::date as day from document d \
           where d.id = i.report_document_id and d.profile_id = i.profile_id and {}) r on true \
         where i.profile_id = $1 and i.status = 'current' \
         order by i.id",
        shown_document_sql(sens)
    );
    let mut out = Vec::new();
    for r in rows(conn, &sql, pid).await? {
        let modality = text(&r, "modality")?.filter(|m| !m.is_empty());
        let title = text(&r, "description")?
            .filter(|d| !d.is_empty())
            .or_else(|| modality.clone())
            .unwrap_or_else(|| t.imaging.to_string());
        let Some(mut e) = event(day(&r, "day")?, "imaging", title, modality, text(&r, "src_id")?, None) else {
            continue;
        };
        let id: Uuid = r.try_get("id")?;
        let uid: String = r.try_get("study_instance_uid")?;
        let open = match (viewer, text(&r, "orthanc_id")?) {
            (Some(slug), Some(_)) => json!(format!("/api/profiles/{slug}/imaging/studies/{uid}/open")),
            _ => Value::Null,
        };
        let report: Option<Uuid> = r.try_get("report")?;
        if let Some(m) = e.json.as_object_mut() {
            m.insert("study_id".into(), json!(id));
            m.insert("study_instance_uid".into(), json!(uid));
            m.insert("study_date".into(), json!(day(&r, "study_date")?.map(|d| py_date(&d))));
            m.insert("report_document_id".into(), json!(report));
            m.insert("viewer_open".into(), open);
            m.insert("series".into(), json!(r.try_get::<Option<i32>, _>("series")?));
            m.insert("instances".into(), json!(r.try_get::<Option<i32>, _>("instances")?));
        }
        e.tie = id.to_string();
        out.push(Some(e));
    }
    Ok(out)
}

/// Documents that are not lab reports (draws are lab events), genome files (genome events) or raw
/// wearables exports (their activities are on the Wearables screen, under read:wearables), on the day
/// they were collected, else reported. A document with neither date has no place on the timeline
/// (the day it was uploaded is not a day anything happened). A document with a sensitive fact is
/// sensitive. A document has no `src`: it is its own source.
async fn documents(conn: &mut PgConnection, pid: Uuid, sens: bool, t: &Words) -> R<Vec<Option<Event>>> {
    let sql = format!(
        "select d.id, d.doc_type, d.filename, coalesce(d.collected_at, d.reported_at)::date as day \
         from document d where d.profile_id = $1 and {shown} \
         and d.doc_type is distinct from 'lab_report' and d.doc_type is distinct from 'genomics' \
         order by d.id",
        shown = shown_document_sql(sens),
    );
    let found = rows(conn, &sql, pid).await?;
    let ids: Vec<Uuid> = found
        .iter()
        .map(|r| r.try_get::<Uuid, _>("id"))
        .collect::<Result<Vec<_>, _>>()?;
    // the provider is the document's issuer, shown only with the document's own scope ([`show_issuers`])
    let issuers = document_issuers(conn, &ids).await?;
    let mut out = Vec::new();
    for r in found {
        let doc_type = text(&r, "doc_type")?;
        let title = t
            .doc_types
            .iter()
            .find(|(k, _)| Some(*k) == doc_type.as_deref())
            .map_or(t.document, |(_, w)| *w);
        let id: Uuid = r.try_get("id")?;
        let Some(mut e) = event(day(&r, "day")?, "document", title.to_string(), None, None, None) else {
            continue;
        };
        e.issuer = issuers.get(&id).cloned().map(|issuer| Issued {
            issuers: vec![issuer],
            rest: None,
        });
        let filename = text(&r, "filename")?.filter(|f| !f.is_empty()).map_or(
            Value::Null,
            |f| json!({"trust": "untrusted_text", "origin": "filename", "text": f}),
        );
        if let Some(m) = e.json.as_object_mut() {
            m.insert("document_id".into(), json!(id));
            m.insert("filename".into(), filename);
            if scope_for(doc_type.as_deref(), false) == "read:genome" {
                m.insert("doc_type".into(), json!(doc_type));
            }
        }
        e.tie = id.to_string();
        out.push(Some(e));
    }
    Ok(out)
}

/// One segment of a bar: `{date, end, label, src, src_label}`, plus `end_unknown: true` for a course
/// that ended on a day nobody recorded (its `end` is null, yet it is not running).
struct Segment {
    date: NaiveDate,
    end: Option<NaiveDate>,
    end_unknown: bool,
    label: String,
    src: Option<String>,
}

impl Segment {
    /// The segment with its source label as the reader may see it (`labels`, [`shown_labels`]).
    fn json(&self, labels: &HashMap<String, Option<String>>) -> Value {
        let src_label = self.src.as_ref().and_then(|s| labels.get(s)).cloned().flatten();
        let mut segment = json!({
            "date": py_date(&self.date),
            "end": self.end.as_ref().map(py_date),
            "label": self.label,
            "src": self.src,
            "src_label": src_label,
        });
        if self.end_unknown {
            segment["end_unknown"] = json!(true);
        }
        segment
    }

    /// With an unknown end, only the start is known to touch a window.
    fn window_end(&self) -> Option<NaiveDate> {
        self.end.or(self.end_unknown.then_some(self.date))
    }

    fn within(&self, from: Option<NaiveDate>, to: Option<NaiveDate>) -> bool {
        from.is_none_or(|f| self.window_end().is_none_or(|e| e >= f)) && to.is_none_or(|t| self.date <= t)
    }
}

/// A row of the bars lane: its type (`diagnosis` | `medication`), label and segments by date.
struct Span {
    kind: &'static str,
    label: String,
    segments: Vec<Segment>,
}

/// The bars lane. A resolved condition with no abatement date is a one-day segment.
/// A stopped or paused course with no stop date has no end and `end_unknown`.
async fn spans(
    conn: &mut PgConnection,
    pid: Uuid,
    sens: bool,
    want: &BTreeSet<&str>,
    window: (Option<NaiveDate>, Option<NaiveDate>),
    today: NaiveDate,
) -> R<Vec<Span>> {
    let mut out: Vec<Span> = Vec::new();
    if want.contains("diagnosis") {
        let sql = format!(
            "select c.text, coalesce(c.onset, c.effective_at::date) as day, c.abatement, c.clinical_status, c.src_id \
             from condition c join src s on s.id = c.src_id where c.profile_id = $1 and {} \
             and c.verification_status not in ('refuted', 'entered-in-error')",
            live("c", sens)
        );
        for r in rows(conn, &sql, pid).await? {
            let Some(start) = day(&r, "day")? else { continue };
            let over = matches!(
                text(&r, "clinical_status")?.as_deref(),
                Some("resolved" | "inactive" | "remission")
            );
            let label = text(&r, "text")?.unwrap_or_default();
            out.push(Span {
                kind: "diagnosis",
                label: label.clone(),
                segments: vec![Segment {
                    date: start,
                    end: day(&r, "abatement")?.or(over.then_some(start)),
                    end_unknown: false,
                    label,
                    src: text(&r, "src_id")?,
                }],
            });
        }
    }
    if want.contains("medication") {
        let sql = format!(
            "select lower(trim(coalesce(nullif(trim(m.ingredient), ''), m.name))) as key, m.name, m.strength, \
             m.started, m.stopped, m.med_status, m.src_id from medication_statement m \
             join src s on s.id = m.src_id where m.profile_id = $1 and m.started is not null and {} \
             order by m.started, m.name, m.src_id",
            live("m", sens)
        );
        let mut by_key: std::collections::BTreeMap<String, Span> = std::collections::BTreeMap::new();
        for r in rows(conn, &sql, pid).await? {
            let Some(start) = day(&r, "started")? else { continue };
            let name = text(&r, "name")?.unwrap_or_default();
            let label = [Some(name.clone()), text(&r, "strength")?]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let end = day(&r, "stopped")?;
            let end_unknown =
                end.is_none() && matches!(text(&r, "med_status")?.as_deref(), Some("stopped" | "on_hold"));
            let seg = Segment {
                date: start,
                end,
                end_unknown,
                label,
                src: text(&r, "src_id")?,
            };
            // the window applies before naming, so a course it removes never names the row
            if !seg.within(window.0, window.1) {
                continue;
            }
            let key: String = r.try_get::<Option<String>, _>("key")?.unwrap_or_default();
            let span = by_key.entry(key).or_insert_with(|| Span {
                kind: "medication",
                label: name.clone(),
                segments: Vec::new(),
            });
            // the row is named after its latest course that has started by today (rows come by start, then
            // name: a tie is stable); the lane draws no bar for a later course, so it never names the row,
            // unless no course has started yet
            if start <= today || span.segments.iter().all(|s| s.date > today) {
                span.label = name;
            }
            span.segments.push(seg);
        }
        out.extend(by_key.into_values());
    }
    for s in &mut out {
        s.segments.retain(|g| g.within(window.0, window.1));
        s.segments.sort_by(|a, b| {
            let (a_end, b_end) = (a.window_end(), b.window_end());
            (a.date, a_end.is_none(), a_end, &a.src).cmp(&(b.date, b_end.is_none(), b_end, &b.src))
        });
    }
    out.retain(|s| !s.segments.is_empty());
    let rank = |k: &str| usize::from(k != "diagnosis");
    out.sort_by(|a, b| {
        (rank(a.kind), a.segments[0].date, &a.label, &a.segments[0].src).cmp(&(
            rank(b.kind),
            b.segments[0].date,
            &b.label,
            &b.segments[0].src,
        ))
    });
    Ok(out)
}

impl Span {
    fn json(&self, labels: &HashMap<String, Option<String>>) -> Value {
        json!({
            "type": self.kind,
            "label": self.label,
            "segments": self.segments.iter().map(|g| g.json(labels)).collect::<Vec<_>>(),
        })
    }
}

/// The labels of the sources events and bars cite, as `perm` may see them: every `src_label` of the
/// answer comes from here ([`issuer::src_labels`]).
async fn shown_labels(
    conn: &mut PgConnection,
    perm: &Permission,
    items: &[Event],
    spans: &[Span],
) -> R<HashMap<String, Option<String>>> {
    let ids: BTreeSet<String> = items
        .iter()
        .filter_map(|e| e.json["src"].as_str().map(str::to_owned))
        .chain(
            spans
                .iter()
                .flat_map(|s| s.segments.iter().filter_map(|g| g.src.clone())),
        )
        .collect();
    let ids: Vec<String> = ids.into_iter().collect();
    Ok(issuer::src_labels(conn, perm, &ids).await?)
}

async fn genome(conn: &mut PgConnection, pid: Uuid, t: &Words) -> R<Vec<Option<Event>>> {
    let sql = "select g.imported_at::date as day, g.assay, g.build, g.owngenome_version, g.src_id \
               from genome_dataset g join src s on s.id = g.src_id where g.profile_id = $1 and g.status = 'current' \
               and not exists (select 1 from document d where d.id = g.document_id and d.status = 'retracted')";
    let mut out = Vec::new();
    for r in rows(conn, sql, pid).await? {
        // the producer and its version ('OwnGenome 1.4.2'); a bare version gets the name once
        let version = match text(&r, "owngenome_version")? {
            Some(v) if v.starts_with("OwnGenome") => v,
            Some(v) => format!("OwnGenome {v}"),
            None => "OwnGenome".into(),
        };
        let assay = text(&r, "assay")?.unwrap_or_default().to_uppercase();
        let build = text(&r, "build")?.unwrap_or_else(|| "None".into());
        out.push(event(
            day(&r, "day")?,
            "genome",
            t.genome.to_string(),
            Some(format!("{version} · {assay} · {build}")),
            text(&r, "src_id")?,
            Some("OwnGenome".into()),
        ));
    }
    Ok(out)
}

/// A report that an imaging event of the answer names is part of that study's event, not a document
/// event of its own. Only a study event the answer holds takes it: with no imaging asked, or a from/to
/// window that leaves the study out, the report stays a document event, so it is never lost.
fn fold_reports(items: &mut Vec<Event>) {
    let named: BTreeSet<String> = items
        .iter()
        .filter(|e| e.kind == "imaging")
        .filter_map(|e| e.json["report_document_id"].as_str().map(str::to_owned))
        .collect();
    items.retain(|e| e.kind != "document" || !e.json["document_id"].as_str().is_some_and(|id| named.contains(id)));
}

/// Python's `repr(sorted(set_of_str))`: `['a', 'b']`.
fn py_list(items: &BTreeSet<&str>) -> String {
    let parts: Vec<String> = items.iter().map(|s| ownhealth_normalize::text::py_repr(s)).collect();
    format!("[{}]", parts.join(", "))
}

async fn timeline(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Query(q): Query<Params>,
) -> R<Json<Value>> {
    let principal = &caller.0;
    let mut e = Errors::new();
    let from = e.date(&q, "from");
    let to = e.date(&q, "to");
    let as_of = e.date(&q, "as_of");
    // an absent lang reads English, the default this route has answered with since 0.4.0
    let lang = e.query_lang(&q).unwrap_or("en");
    e.done()?;
    let types = param(&q, "types").filter(|t| !t.is_empty());

    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, None, None).await?;
    let asked: BTreeSet<&str> = match types {
        None => TYPES.into_iter().collect(),
        Some(t) => t.split(',').map(str::trim).filter(|x| !x.is_empty()).collect(),
    };
    let unknown: BTreeSet<&str> = asked.iter().copied().filter(|t| !TYPES.contains(t)).collect();
    if !unknown.is_empty() {
        return Err(Fail::Api(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "bad_input",
            format!("Unknown types: {}", py_list(&unknown)),
        )));
    }
    let want: BTreeSet<&str> = asked.iter().copied().filter(|k| perm.has(scope(k))).collect();
    for kind in &want {
        perm.record_read(&[scope(kind)]);
    }
    let withheld: Vec<&str> = asked.difference(&want).copied().collect();
    let t = ownhealth_core::langs::pick(WORDS, lang);
    let sens = perm.may_read_sensitive("read:records");
    let pid = perm.profile.id;
    let today = as_of.unwrap_or_else(super::core::local_today);

    let mut events: Vec<Option<Event>> = Vec::new();
    if want.contains("lab") {
        events.extend(
            labs(
                &mut tx,
                pid,
                perm.may_read_sensitive("read:labs"),
                perm.profile.sex_at_birth.as_deref(),
                t,
            )
            .await?,
        );
    }
    // the viewer opens with the reader's own read:records only (imaging_proxy.rs viewer_permission)
    let viewer = perm
        .own_scopes
        .contains("read:records")
        .then_some(perm.profile.slug.as_str());
    events.extend(records(&mut tx, pid, sens, t, &want, viewer, today).await?);
    if want.contains("genome") {
        events.extend(genome(&mut tx, pid, t).await?);
    }
    let (from_day, to_day) = (from, to);
    let from = from.map(|d| py_date(&d));
    let to = to.map(|d| py_date(&d));
    let mut items: Vec<Event> = events
        .into_iter()
        .flatten()
        .filter(|e| from.as_ref().is_none_or(|f| &e.date >= f) && to.as_ref().is_none_or(|t| &e.date <= t))
        .collect();
    fold_reports(&mut items);
    show_issuers(&perm, &mut items);
    // newest first, as Python's sort(reverse=True); the src breaks the remaining ties
    items.sort_by(|a, b| {
        (&b.date, b.kind, &b.title)
            .cmp(&(&a.date, a.kind, &a.title))
            .then(a.tie.cmp(&b.tie))
    });
    let spans = spans(&mut tx, pid, sens, &want, (from_day, to_day), today).await?;
    let labels = shown_labels(&mut tx, &perm, &items, &spans).await?;
    for e in &mut items {
        let shown = e.json["src"].as_str().and_then(|s| labels.get(s)).cloned().flatten();
        e.json["src_label"] = json!(shown);
    }
    let spans: Vec<Value> = spans.iter().map(|s| s.json(&labels)).collect();

    let mut a = AuditEvent::new(principal.actor_kind(), "ui", "read");
    a.actor_id = principal.user_id;
    a.token_id = principal.token_id;
    a.tool = Some("GET /api/profiles/{p}/timeline".into());
    a.profile_id = Some(pid);
    a.resource_type = Some("timeline".into());
    a.rows_out = Some(i32::try_from(items.len()).unwrap_or(i32::MAX));
    a.withheld = (!withheld.is_empty()).then(|| json!({"by_scope": withheld}));
    write_audit(&mut tx, &a).await?;
    tx.commit().await?;
    let events: Vec<Value> = items.into_iter().map(|e| e.json).collect();
    Ok(Json(
        json!({"events": events, "spans": spans, "withheld": {"by_scope": withheld}}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(table: &[(&'static str, &'static str)]) -> BTreeSet<&'static str> {
        table.iter().map(|(k, _)| *k).collect()
    }

    /// Every language but English translates each stored status word and document type the Spanish
    /// table does, so no timeline shows a raw code; English keeps a code as it reads and translates
    /// only the ones Spanish has too.
    #[test]
    fn every_language_names_every_status_word_and_document_type() {
        for (lang, w) in WORDS {
            let (enums, docs) = (keys(w.enums), keys(w.doc_types));
            if *lang == "en" {
                assert!(enums.is_subset(&keys(ES.enums)), "en enums");
            } else {
                assert_eq!(enums, keys(ES.enums), "{lang} enums");
            }
            assert_eq!(docs, keys(ES.doc_types), "{lang} doc_types");
        }
        assert_eq!(
            DE.word(Some("entered-in-error".into())).as_deref(),
            Some("irrtümlich erfasst")
        );
    }
}
