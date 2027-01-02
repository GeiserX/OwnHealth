//! A lab report leaves, by a move or a retraction, and another report that printed the same results stays (#632).
//!
//! A repeated row has no result of its own: it cites the one of the first report
//! ([`ownhealth_core::dedup::link_observation`]). So the result is withdrawn with its file, and a new one is stored for
//! the report that stays, because that report holds it too. How the report that stays groups its draw, and whether it is
//! a preliminary one, are its own.
//!
//! Only the plain case does that by itself: the import stored the result without a person, the result has no label, and
//! both reports print the same row for the same sample time. Else the row of the report that stays waits for a person, as
//! it is printed and with the labels of the result.
//!
//! A file approved from a clinical archive is left out: its source shows what each result says that it cites, so one
//! source would tell of the withdrawn result and of the new one.

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use ownhealth_core::acceptance::Check;
use ownhealth_core::observations::{
    CommitOptions, EffectivePrecision, EffectiveTiming, Observation, ObservationIn, commit_observation,
    get_observation, same_printed_name,
};
use ownhealth_core::provenance::{SrcIn, SrcRef, get_src};
use ownhealth_core::review::{
    NO_COLLECTION_DATE, NUMBER_FORMATS, RouteFact, collected_precision, draw_key, route_fact,
};
use ownhealth_core::{Error, Result, lifecycle, review_locks};
use ownhealth_normalize::resolve::{named_specimen, says_blood, specimen_from_name, system_fits};
use ownhealth_normalize::{Normalized, RowIn, normalize_pdf_row, printed_language, tables};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

/// The columns of a printed row that must say the same in both reports.
const CELLS: [&str; 5] = ["name", "value", "unit", "ref_range", "flag"];

/// The reason of a number that can be read in two ways.
const UNCLEAR: &str = "ambiguous_separator";

/// A confirmed row of a report that stays, and the source that cites the result with it.
#[derive(Debug, sqlx::FromRow)]
struct Citation {
    row_id: Uuid,
    src_id: String,
    document_id: Uuid,
    page_no: i32,
    bbox: Vec<f32>,
    cells: Value,
    row_conf: f32,
    /// What the import found wrong with the row.
    reasons: Vec<String>,
    run_id: Uuid,
    language: Option<String>,
    /// The language whose separators the import read the row with ([`NUMBER_FORMATS`]), when that is known.
    number_format: Option<String>,
    provider: Option<String>,
    collected_at: Option<DateTime<Utc>>,
    /// What `collected_at` does not show ([`ownhealth_core::review::COLLECTED_PRECISION`]).
    precision: Option<String>,
    /// The day that a person chose for the report.
    chosen: Option<NaiveDate>,
    reported_at: Option<DateTime<Utc>>,
    preliminary: bool,
    template: Option<String>,
    sample_hash: Option<String>,
    /// The draw of the other results of the report, when they share one.
    own_key: Option<String>,
    /// The code of the result that the row cites, when each version up to that one has the same code.
    read_as: Option<String>,
}

impl Citation {
    fn cell(&self, kind: &str) -> Option<&str> {
        cell(&self.cells, kind)
    }

    /// When the sample was taken, with as much of the time as the report states. None when it states no date.
    fn timing(&self) -> Option<EffectiveTiming> {
        let Some(at) = self.collected_at else {
            return self
                .reported_at
                .map(|at| EffectiveTiming::unspecified(at.fixed_offset()));
        };
        Some(match self.chosen {
            // at the instant where the import stores a date alone: `at` keeps the clock of an accepted row
            Some(day) => EffectiveTiming::date_only(day.and_time(NaiveTime::MIN).and_utc().fixed_offset(), day),
            None => EffectiveTiming::new(
                at.fixed_offset(),
                // the import kept no precision then: the time is not known to be exact, so a person decides
                collected_precision(at.time(), self.precision.as_deref()).unwrap_or(EffectivePrecision::Unspecified),
            ),
        })
    }

    /// The key that groups the results of one draw of this report, as its import writes it.
    fn draw_key(&self) -> String {
        let built = || {
            let day = self.timing().map(|timing| timing.calendar_date());
            draw_key(
                self.template.as_deref(),
                day,
                self.sample_hash.as_deref(),
                self.document_id,
            )
        };
        self.own_key.clone().unwrap_or_else(built)
    }

    fn source(&self, label: Option<String>, profile: Uuid) -> SrcIn {
        SrcIn {
            profile_id: Some(profile),
            document_id: Some(self.document_id),
            page_no: Some(self.page_no),
            bbox: <[f32; 4]>::try_from(self.bbox.as_slice())
                .ok()
                .map(|b| b.map(f64::from)),
            label,
            extraction_run_id: Some(self.run_id),
            candidate_row_id: Some(self.row_id),
            ..SrcIn::new("document_region")
        }
    }
}

/// The text of one cell of a printed row, none when it is empty.
fn cell<'a>(cells: &'a Value, kind: &str) -> Option<&'a str> {
    let text = cells[kind]["text"].as_str()?.trim();
    (!text.is_empty()).then_some(text)
}

fn same_cells(a: &Value, b: &Value) -> bool {
    CELLS.iter().all(|kind| match (*kind, cell(a, kind), cell(b, kind)) {
        ("name", Some(a), Some(b)) => same_printed_name(a, b),
        ("name" | "value", None, _) | ("name" | "value", _, None) => false,
        (_, a, b) => a == b,
    })
}

/// Whether the specimen that a row names itself, if it does, fits the code of the stored result. A specimen in a
/// heading above the row is not kept with a repeated row, so it cannot be compared here.
fn specimen_fits(citation: &Citation, stored: &Observation) -> bool {
    let named = citation
        .cell("name")
        .and_then(|name| specimen_from_name(&tables::fold(name)));
    let system = stored.loinc.as_deref().and_then(|code| tables::loinc_codes().get(code));
    match (named, system) {
        (None, _) => true,
        (Some(named), Some(code)) => system_fits(&code.system, Some(named)),
        (Some(named), None) => stored.specimen.as_deref() == Some(named),
    }
}

/// Whether it is known how much of the time was printed. Two times of which that is not known can be different ones.
fn is_known(time: &EffectiveTiming) -> bool {
    time.precision() != EffectivePrecision::Unspecified
}

/// The confirmed rows that cite `result`, of active reports of the same person that are not among `leaving`, the
/// oldest report first. A report that was read again has a row of each reading: the newest one at a place of the page
/// counts. A place that no later reading has, or whose later row a person rejected, keeps its earlier row.
async fn citations(conn: &mut PgConnection, result: &Observation, leaving: &[Uuid]) -> Result<Vec<Citation>> {
    // only a source that belongs to the same profile as the result
    let cited = sqlx::query_as(
        "select c.id as row_id, s.id as src_id, d.id as document_id, c.page_no, c.bbox, c.cells, c.row_conf, \
           c.reasons, d.flags->$4::text->>c.page_no::text as number_format, \
           c.extraction_run_id as run_id, d.language, d.provider_name as provider, \
           d.collected_at, d.flags->>'collected_precision' as precision, (d.flags->'dates'->>'chosen')::date as chosen, \
           d.reported_at, d.report_status is not distinct from 'preliminary' as preliminary, \
           d.provider_fingerprint as template, d.flags->>'sample_hash' as sample_hash, \
           (select min(o.report_key) from observation o where o.document_id = d.id \
              and o.status in ('current', 'provisional') having count(distinct o.report_key) = 1) as own_key, \
           (with recursive version as ( \
              select o.id, o.supersedes, o.loinc from observation o \
              where o.id = c.observation_id and o.profile_id = $2 \
              union select o.id, o.supersedes, o.loinc from version v \
              join observation o on o.id = v.supersedes and o.profile_id = $2) \
            select min(loinc) from version having count(distinct coalesce(loinc, '')) = 1) as read_as \
         from observation_link l join src s on s.id = l.src_id join candidate_row c on c.id = s.candidate_row_id \
         join document d on d.id = l.document_id \
         where l.observation_id = $1 and c.state = 'confirmed' and d.status = 'active' and d.profile_id = $2 \
           and coalesce(s.profile_id, $2) = $2 and d.id <> all($3) and coalesce(s.import_ref, '') not like 'archive:%' \
         order by d.created_at, d.id, c.page_no, c.id",
    )
    .bind(result.id)
    .bind(result.profile_id)
    .bind(leaving)
    .bind(NUMBER_FORMATS)
    .fetch_all(&mut *conn)
    .await?;
    newest_readings(conn, cited).await
}

/// `cited` without the rows whose place on the page a later reading of the same report has read again. A rejected row
/// has no result and no card, so it takes the place of none.
///
/// The report keeps the time and the separators of its last reading only, also when that one found no row. A row of an
/// earlier one that is left has neither.
async fn newest_readings(conn: &mut PgConnection, mut cited: Vec<Citation>) -> Result<Vec<Citation>> {
    if cited.is_empty() {
        return Ok(cited);
    }
    let runs: Vec<Uuid> = cited.iter().map(|c| c.run_id).collect();
    let later: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "select r.id, later.id from extraction_run r join extraction_run later on later.document_id = r.document_id \
         where r.id = any($1) and later.status = 'done' \
           and (later.started_at, later.id) > (r.started_at, r.id) and later.extractor <> 'agent'",
    )
    .bind(&runs)
    .fetch_all(&mut *conn)
    .await?;
    // most reports are read once, and no index finds the rows of a reading: look at them only when there is one
    if later.is_empty() {
        return Ok(cited);
    }
    let rows: Vec<Uuid> = cited.iter().map(|c| c.row_id).collect();
    let (earlier, later): (Vec<Uuid>, Vec<Uuid>) = later.into_iter().unzip();
    let read_again: Vec<Uuid> = sqlx::query_scalar(
        "select c.id from candidate_row c \
         join unnest($2::uuid[], $3::uuid[]) as reading (earlier, later) on reading.earlier = c.extraction_run_id \
         join candidate_row again on again.extraction_run_id = reading.later \
           and again.page_no = c.page_no and again.bbox = c.bbox and again.state <> 'rejected' \
         where c.id = any($1)",
    )
    .bind(&rows)
    .bind(&earlier)
    .bind(&later)
    .fetch_all(conn)
    .await?;
    cited.retain(|c| !read_again.contains(&c.row_id));
    for citation in cited.iter_mut().filter(|c| earlier.contains(&c.run_id)) {
        (citation.collected_at, citation.reported_at, citation.number_format) = (None, None, None);
    }
    Ok(cited)
}

/// Withdraw the live result `id`, which leaves with the reports `leaving`, and keep its value for the reports that
/// repeat it: a new result of one of them stands in its place, or their rows wait for a person.
///
/// The caller holds the documents of `leaving` and, by the plan of the change, those that cite the result
/// ([`review_locks::lock_document_for_change`]). One that cited it since then is held here without a wait, or the change
/// fails as busy.
pub(crate) async fn withdraw(conn: &mut PgConnection, id: Uuid, reason: &str, leaving: &[Uuid]) -> Result<()> {
    review_locks::hold_replaced_result(&mut *conn, id).await?;
    // read after the wait for the result: nothing more can cite it now
    let stored = get_observation(&mut *conn, id).await?;
    let stored = stored.ok_or_else(|| Error::Lifecycle(format!("observation {id} is gone")))?;
    let cited = citations(&mut *conn, &stored, leaving).await?;
    if cited.is_empty() {
        lifecycle::retract(&mut *conn, "observation", id, reason).await?;
        return Ok(());
    }
    let printed: Option<Value> = sqlx::query_scalar("select cells from candidate_row where id = $1")
        .bind(stored.candidate_row_id)
        .fetch_optional(&mut *conn)
        .await?;
    // what a person accepted, corrected or labelled, a person decides again
    let plain = stored.accepted_by == "auto" && stored.sensitivity.is_empty();
    let equal: Vec<&Citation> = cited
        .iter()
        .filter(|c| {
            plain
                && printed.as_ref().is_some_and(|cells| same_cells(cells, &c.cells))
                && c.timing()
                    .is_some_and(|printed| is_known(&printed) && printed == stored.timing())
                && specimen_fits(c, &stored)
        })
        .collect();
    match equal.first() {
        Some(citation) => {
            let starts = lifecycle::retract_for_new_row(&mut *conn, "observation", id, reason).await?;
            // a final report that prints the value confirms it
            let status = if equal.iter().all(|c| c.preliminary) {
                "provisional"
            } else {
                "current"
            };
            store_for(&mut *conn, &stored, citation, status, starts, leaving).await?;
        }
        None => {
            lifecycle::retract(&mut *conn, "observation", id, reason).await?;
            for citation in &cited {
                // The number that the first report's import read in the same printed text. What a person accepted or
                // corrected can be another number, so it does not tell how the text is read.
                let same_text = |cells: &Value| cell(cells, "value") == citation.cell("value");
                let own = stored.accepted_by == "auto" && printed.as_ref().is_some_and(same_text);
                let read = stored.value_num.filter(|_| own);
                ask(&mut *conn, &stored, citation, read).await?;
            }
        }
    }
    Ok(())
}

/// Store the withdrawn result for the report of `citation`. It starts at `starts`, when the withdrawn one ended.
async fn store_for(
    conn: &mut PgConnection,
    stored: &Observation,
    citation: &Citation,
    status: &str,
    starts: DateTime<Utc>,
    leaving: &[Uuid],
) -> Result<()> {
    let result = ObservationIn {
        document_id: Some(citation.document_id),
        candidate_row_id: Some(citation.row_id),
        report_key: Some(citation.draw_key()),
        ..stored.correction_input(stored.preserved_effective_at())
    };
    let src = SrcRef::Id(citation.src_id.clone());
    let options = CommitOptions {
        status,
        recorded_at: Some(starts),
        ..CommitOptions::new(&stored.accepted_by)
    }
    .with_timing(&stored.timing());
    let new = commit_observation(&mut *conn, &result, &src, options).await?;
    // the active reports that repeat it, that one too, cite the new result now, each since the day it did:
    // only a source that belongs to the same profile as the result
    sqlx::query(
        "insert into observation_link (observation_id, src_id, document_id, linked_at) \
         select $2, l.src_id, l.document_id, l.linked_at from observation_link l join document d on d.id = l.document_id \
         join src s on s.id = l.src_id \
         where l.observation_id = $1 and d.profile_id = $3 and d.status = 'active' and d.id <> all($4) \
           and coalesce(s.profile_id, $3) = $3 \
           and coalesce(s.import_ref, '') not like 'archive:%' \
         on conflict do nothing",
    )
    .bind(stored.id)
    .bind(new.id)
    .bind(stored.profile_id)
    .bind(leaving)
    .execute(&mut *conn)
    .await?;
    // a row names the version its import found, which can be an earlier one than the withdrawn
    sqlx::query(
        "with recursive version as ( \
           select id, supersedes from observation where id = $1 \
           union all select o.id, o.supersedes from version v join observation o on o.id = v.supersedes) \
         update candidate_row c set observation_id = $2 from observation_link l join src s on s.id = l.src_id \
         where l.observation_id = $2 and s.candidate_row_id = c.id and c.state = 'confirmed' \
           and c.observation_id in (select id from version)",
    )
    .bind(stored.id)
    .bind(new.id)
    .execute(conn)
    .await?;
    Ok(())
}

/// The row as its import read it, and whether its separators are unclear. An earlier import did not keep the language it
/// read them with. Then the row is read both ways, `known` says which of two numbers it is, and a person looks at it.
async fn read_row(
    conn: &mut PgConnection,
    row: &RowIn<'_>,
    citation: &Citation,
    known: Option<Decimal>,
) -> Result<(Normalized, bool)> {
    let warned = citation.reasons.iter().any(|reason| reason == UNCLEAR);
    let read = normalize_pdf_row(&mut *conn, row).await?;
    if citation.number_format.is_some() {
        return Ok((read, warned));
    }
    // every language but English writes a decimal comma
    let lang = if row.lang == "en" { "es" } else { "en" };
    let other = normalize_pdf_row(conn, &RowIn { lang, ..row.clone() }).await?;
    let numbers = |n: &Normalized| (n.observation.value_num, n.observation.ref_low, n.observation.ref_high);
    let unclear = numbers(&read) != numbers(&other);
    let (mine, others) = (read.observation.value_num, other.observation.value_num);
    let read = if known.is_some() && known == others && known != mine {
        other
    } else {
        read
    };
    Ok((read, warned || unclear))
}

/// Ask a person about the row of `citation`, as its report prints it. `known` is the number that another report's import
/// read in the same printed text.
async fn ask(conn: &mut PgConnection, stored: &Observation, citation: &Citation, known: Option<Decimal>) -> Result<()> {
    let printed = citation.timing();
    // as the import does: the check below tells that this is no printed date
    let timing = printed.unwrap_or_else(|| EffectiveTiming::unspecified(Utc::now().fixed_offset()));
    let name = tables::fold(citation.cell("name").unwrap_or_default());
    let stated = specimen_from_name(&name);
    // The heading that said urine is not kept with the row. The code of the cited result tells it, unless a version of
    // that result had another code, or the name says another specimen itself.
    let urine = |code: Option<&str>| named_specimen(code) == Some("Urine");
    let read_as = citation
        .read_as
        .as_deref()
        .filter(|code| urine(Some(*code)) && !says_blood(&name) && stated.is_none_or(|named| named == "Urine"));
    let mut row = RowIn {
        profile_id: stored.profile_id,
        printed_name: citation.cell("name").unwrap_or_default(),
        printed_value: citation.cell("value").unwrap_or_default(),
        printed_unit: citation.cell("unit"),
        printed_range: citation.cell("ref_range"),
        printed_flag: citation.cell("flag"),
        timing,
        lang: citation
            .number_format
            .as_deref()
            .unwrap_or_else(|| printed_language(citation.language.as_deref(), "en").locale),
        specimen: None,
        provider: citation.provider.as_deref(),
        loinc: None,
        method: None,
        document_id: Some(citation.document_id),
    };
    let (mut read, mut unclear) = read_row(&mut *conn, &row, citation, known).await?;
    // a urine test never comes back as a test of another specimen
    if let Some(code) = read_as
        && !urine(read.observation.loinc.as_deref())
    {
        row.loinc = Some(code);
        (read, unclear) = read_row(&mut *conn, &row, citation, known).await?;
    }
    let Normalized {
        mut observation,
        mut checks,
    } = read;
    if unclear && !checks.iter().any(|check| check.reason.as_deref() == Some(UNCLEAR)) {
        checks.push(Check::fail("value", UNCLEAR));
    }
    observation.document_id = Some(citation.document_id);
    observation.candidate_row_id = Some(citation.row_id);
    observation.report_key = Some(citation.draw_key());
    for label in &stored.sensitivity {
        if !observation.sensitivity.contains(label) {
            observation.sensitivity.push(label.clone());
        }
    }
    if printed.is_none() {
        checks.push(Check {
            name: "dates".into(),
            ok: false,
            detail: Some(NO_COLLECTION_DATE.into()),
            reason: Some("date_invalid".into()),
        });
    }
    // no other check has to fail, and this one says no more than that a person decides
    checks.push(Check {
        name: "repeated_row".into(),
        ok: false,
        detail: None,
        reason: Some("other".into()),
    });
    let label = get_src(&mut *conn, &citation.src_id)
        .await?
        .and_then(|src| src["label"].as_str().map(str::to_string));
    let src = citation.source(label, stored.profile_id);
    let shown = json!({"cells": citation.cells, "page_no": citation.page_no, "bbox": citation.bbox});
    let fact = RouteFact {
        candidate_row_id: Some(citation.row_id),
        extra_payload: shown.as_object().cloned().or_else(|| Some(Map::new())),
        provisional: citation.preliminary,
        timing: Some(timing),
        ..RouteFact::new(
            &observation,
            timing.precision(),
            &src,
            &checks,
            f64::from(citation.row_conf),
            "rules_text",
            "matched",
        )
    };
    route_fact(&mut *conn, fact).await?;
    sqlx::query("update candidate_row set state = 'in_review', observation_id = null where id = $1")
        .bind(citation.row_id)
        .execute(conn)
        .await?;
    Ok(())
}
