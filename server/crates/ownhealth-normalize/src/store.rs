//! The parts of `normalize/__init__.py` that read or write the database: `normalize_row` with its
//! duplicate check, household aliases, `rederive` and its job.

use std::collections::{BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, TimeZone, Utc};
use futures::future::BoxFuture;
use ownhealth_core::acceptance::Check;
use ownhealth_core::access::Permission;
use ownhealth_core::fhir::{Received, ValuePart, sent_ucum};
use ownhealth_core::jobs::{self, Job, JobContext, JobError};
use ownhealth_core::lock_set::LockSet;
pub use ownhealth_core::observations::{BoundsSource, RefBasis};
use ownhealth_core::observations::{
    CommitOptions, Edited, EffectiveTiming, Observation, ObservationIn, register_judge,
    supersede_observation_with_options,
};
use ownhealth_core::provenance::SrcRef;
use ownhealth_core::pyjson::py_decimal_str;
use ownhealth_core::review::{ReviewItemIn, create_item};
use ownhealth_core::review_locks::{RESULTS_ARRIVED, lock_rederived_documents};
use ownhealth_core::{Error, Result};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::held::ResultReader;
use crate::text::{AGE_KEYS, Age, is_literal_result, looks_like_range, py_repr};
use crate::units::UnitInput;
use crate::{
    DeriveIn, Derived, Normalized, ParsedValue, RefRange, RowIn, derivation_version, derive, derive_measurement,
    parse_range, parse_value, pick_range_at, resolve, tables,
};

const LANE: &str = "lane A (ownhealth-normalize)";

fn fail(name: &str, reason: &str, detail: String) -> Check {
    Check {
        detail: Some(detail),
        ..Check::fail(name, reason)
    }
}

#[derive(sqlx::FromRow, Default)]
struct ProfileFacts {
    household_id: Option<Uuid>,
    sex_at_birth: Option<String>,
    birth_date: Option<NaiveDate>,
}

async fn profile(conn: &mut PgConnection, profile_id: Uuid) -> Result<ProfileFacts> {
    Ok(
        sqlx::query_as("select household_id, sex_at_birth, birth_date from profile where id = $1")
            .bind(profile_id)
            .fetch_optional(conn)
            .await?
            .unwrap_or_default(),
    )
}

/// The days the recorded pregnancies of a profile cover, each from its start (or 280 days before its
/// due date) to its end (or 42 days after its due date, or 300 days after its start when it states
/// neither).
#[derive(Debug, Clone, Default)]
pub struct PregnantDays(Vec<(NaiveDate, NaiveDate)>);

impl PregnantDays {
    /// The pregnancies current now, or those the store knew at `as_of`. A database not yet migrated to
    /// the pregnancy table (a demo seeded before an upgrade) records none.
    pub async fn load(conn: &mut PgConnection, profile_id: Uuid, as_of: Option<DateTime<Utc>>) -> Result<Self> {
        let recorded: bool = sqlx::query_scalar("select to_regclass('pregnancy_episode') is not null")
            .fetch_one(&mut *conn)
            .await?;
        if !recorded {
            return Ok(Self::default());
        }
        let sql = format!(
            "select coalesce(start_on, estimated_due_on - 280), \
                    coalesce(ended_on, estimated_due_on + 42, start_on + 300) \
             from pregnancy_episode where profile_id = $1 and {}",
            ownhealth_core::lifecycle::visible_sql("", "$2")
        );
        Ok(Self(
            sqlx::query_as(AssertSqlSafe(sql))
                .bind(profile_id)
                .bind(as_of)
                .fetch_all(conn)
                .await?,
        ))
    }

    pub fn covers(&self, day: NaiveDate) -> bool {
        self.0.iter().any(|(from, to)| *from <= day && day <= *to)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// True when a current pregnancy episode of the profile covers `date` ([`PregnantDays`]).
pub async fn pregnant_on(conn: &mut PgConnection, profile_id: Uuid, date: NaiveDate) -> Result<bool> {
    Ok(PregnantDays::load(conn, profile_id, None).await?.covers(date))
}

/// Age in completed calendar years on the observation date.
pub fn age_at(birth: Option<NaiveDate>, on: NaiveDate) -> Option<i32> {
    let b = birth?;
    Some(on.year() - b.year() - i32::from((on.month(), on.day()) < (b.month(), b.day())))
}

/// A profile's sex at birth as reference bands read it: `female` or `male`, else unknown. The stored
/// value `unknown` and a blank are both missing, never a third sex that matches unlabelled bands.
pub fn known_sex(sex_at_birth: Option<&str>) -> Option<&'static str> {
    match sex_at_birth.map(str::trim) {
        Some("female") => Some("female"),
        Some("male") => Some("male"),
        _ => None,
    }
}

/// Whether a band for pregnancy could judge a row with this printed range and basis for a person
/// of `sex_at_birth` (issue 432): the rule the judging uses ([`JudgingContext::new`],
/// `decide_outcome`), without the pregnancy record. A printed or received range read with a band
/// for pregnancy, or received bounds the source sent beside one (`pregnancy_range_sent`), for a
/// person not known to be male. What a reader is shown of such a row depends on whether a pregnancy
/// is recorded on its date ([`show_judgements`]).
///
/// Only facts a reader of the row already sees decide it: its printed range, the bit its source set
/// and the profile's sex at birth. Never a pregnancy episode, nor a judgement made with one
/// (`assumed_not_pregnant` is one), so the answer is the same whether or not a pregnancy is
/// recorded. A row stored before migration 1803 has no basis: its printed range is read in every
/// language we know.
pub fn pregnancy_band_could_judge(
    printed_ref_range: Option<&str>,
    basis: Option<&RefBasis>,
    sex_at_birth: Option<&str>,
) -> bool {
    if known_sex(sex_at_birth) == Some("male") {
        return false;
    }
    // the status reads every result of a profile through here: only a range that names a pregnancy
    // is parsed
    let named = || printed_ref_range.filter(|pr| crate::text::names_pregnancy(pr));
    let banded = |pr: &str, lang: &str, unit: Option<&str>| {
        parse_range(pr, lang, unit).is_ok_and(|bands| bands.iter().any(crate::text::is_pregnancy_band))
    };
    let Some(basis) = basis else {
        return named().is_some_and(|pr| tables::LANGS.into_iter().any(|lang| banded(pr, lang, None)));
    };
    if basis.pregnancy_range_sent {
        return true;
    }
    if basis.source == BoundsSource::Typed {
        // a typed range is one band, never one for pregnancy
        return false;
    }
    named().is_some_and(|pr| banded(pr, basis.lang.as_str(), basis.unit.as_deref()))
}

/// Whether a reader who may not read `row`'s sensitive results (no `read:sensitive` for its
/// category) is shown no assessment of it: a band for pregnancy could judge it
/// ([`pregnancy_band_could_judge`]).
pub fn pregnancy_assessment_withheld(row: &Observation, perm: &Permission) -> bool {
    !perm.may_read_sensitive(ownhealth_core::observations::category_scope(&row.category))
        && pregnancy_band_could_judge(
            row.printed_ref_range.as_deref(),
            row.basis(),
            perm.profile.sex_at_birth.as_deref(),
        )
}

/// Drop what a pregnancy decides from a row as it is shown (issue 432): its flag, its range bounds
/// and applicability, the basis's note that it assumed no pregnancy, and the same parts of its
/// stored resource ([`withhold_fhir_assessment`]). The value, its unit and the printed range stay,
/// as for an unassessed result, except a range picked from those a source sent beside one for
/// pregnancy: a recorded pregnancy picks none, so that range is a judgement too. Only a copy for a
/// reader is changed, never a stored row.
pub fn withhold_assessment(row: &mut Observation) {
    if row.basis().is_some_and(|basis| basis.pregnancy_range_sent) {
        row.printed_ref_range = None;
    }
    row.interpretation = None;
    row.ref_low = None;
    row.ref_high = None;
    row.ref_applies = None;
    if let Some(basis) = row.ref_basis.as_mut() {
        basis.assumed_not_pregnant = false;
    }
    withhold_fhir_assessment(&mut row.fhir);
}

/// [`withhold_assessment`] for a result a review item holds, as its payload carries it (an
/// `ObservationIn`): no flag, bounds, applicability or basis, and no range picked from those a
/// source sent beside one for pregnancy. The value, its unit and a printed range stay. The basis
/// goes whole: a held row is judged with a recorded pregnancy, and no reader is shown a basis.
pub fn withhold_held_assessment(observation: &mut Map<String, Value>) {
    let sent_beside = observation
        .get("ref_basis")
        .and_then(|basis| basis.get("pregnancy_range_sent"))
        .and_then(Value::as_bool)
        == Some(true);
    for key in ["interpretation", "ref_low", "ref_high", "ref_applies", "ref_basis"] {
        if let Some(value) = observation.get_mut(key) {
            *value = Value::Null;
        }
    }
    if sent_beside && let Some(range) = observation.get_mut("printed_ref_range") {
        *range = Value::Null;
    }
}

/// Drop `interpretation` and `referenceRange` from a stored Observation resource and from each of
/// its components: the parts a pregnancy decides (issue 432).
pub fn withhold_fhir_assessment(resource: &mut Value) {
    let Some(resource) = resource.as_object_mut() else {
        return;
    };
    resource.shift_remove("interpretation");
    resource.shift_remove("referenceRange");
    if let Some(Value::Array(components)) = resource.get_mut("component") {
        for component in components.iter_mut().filter_map(Value::as_object_mut) {
            component.shift_remove("interpretation");
            component.shift_remove("referenceRange");
        }
    }
}

/// The flag that stands when no range judges a result: the one its source sent with it, if any.
pub fn unjudged_flag(basis: Option<&RefBasis>, printed_flag: Option<&str>) -> Option<String> {
    basis.and_then(|basis| stored_flag(None, basis, printed_flag))
}

/// Leave the FHIR form of a result unjudged for an export: no flag but the one its source sent
/// (`sent`, [`unjudged_flag`]), which a range may have replaced in the stored form, and no bounds. The
/// text of a range that names its own band for pregnancy stays, so reading the export back reads that
/// band again. A range picked from several a source sent goes whole: the row holds only that one, so
/// neither its bounds nor its text says that one for pregnancy was sent beside it, and reading either
/// back would judge the result. Only the part the row's value came from (`import_ref`, `loinc`) holds
/// its judgement: another component keeps what its source sent.
pub fn unjudge_fhir(
    resource: &mut Value,
    basis: Option<&RefBasis>,
    sent: Option<&str>,
    import_ref: Option<&str>,
    loinc: Option<&str>,
) {
    let Some(part) = ownhealth_core::fhir::value_part_mut(resource, ValuePart::of_import_ref(import_ref), loinc) else {
        return;
    };
    match sent {
        Some(flag) => {
            let system = "http://terminology.hl7.org/CodeSystem/v3-ObservationInterpretation";
            part.insert(
                "interpretation".into(),
                json!([{"coding": [{"system": system, "code": flag}]}]),
            );
        }
        None => {
            part.shift_remove("interpretation");
        }
    }
    if basis.is_some_and(|basis| basis.pregnancy_range_sent) {
        part.shift_remove("referenceRange");
    } else if let Some(Value::Array(ranges)) = part.get_mut("referenceRange") {
        for range in ranges.iter_mut().filter_map(Value::as_object_mut) {
            range.shift_remove("low");
            range.shift_remove("high");
        }
    }
}

/// The one step every read of stored results takes for its reader (issues 432 and 517). A stored
/// judgement never depends on a pregnancy, so recording one changes no row, id or time. What it
/// means for a result a band for pregnancy could judge is applied here, on the reader's copy:
///
/// - a reader without `read:sensitive` for its category is shown it unassessed, whether or not a
///   pregnancy is recorded, so nothing shown tells a pregnancy apart;
/// - any other reader, the owner included, is shown it unassessed when a recorded pregnancy covers
///   its date (no trimester is known here, so no range is valid evidence), but for the flag its
///   source sent, and as stored when none does.
///
/// `as_of` is the instant the rows were read at: the pregnancies known then decide.
pub async fn show_judgements(
    conn: &mut PgConnection,
    rows: &mut [Observation],
    perm: &Permission,
    as_of: Option<DateTime<Utc>>,
) -> Result<()> {
    let mut days: Option<PregnantDays> = None;
    for row in rows {
        if pregnancy_assessment_withheld(row, perm) {
            withhold_assessment(row);
            continue;
        }
        if !pregnancy_band_could_judge(
            row.printed_ref_range.as_deref(),
            row.basis(),
            perm.profile.sex_at_birth.as_deref(),
        ) {
            continue;
        }
        if days.is_none() {
            days = Some(PregnantDays::load(&mut *conn, perm.profile.id, as_of).await?);
        }
        if days.as_ref().is_some_and(|days| days.covers(row.local_date())) {
            let flag = unjudged_flag(row.basis(), row.printed_flag.as_deref());
            withhold_assessment(row);
            row.interpretation = flag;
        }
    }
    Ok(())
}

/// The passing range check of a result judged on the general band while its report also gives a
/// range for pregnancy and nothing records whether she is pregnant (issue 432): the assumption is
/// said, never silent. The printed and the received range paths both carry it.
pub fn assumed_not_pregnant_check() -> Check {
    Check {
        name: "range".into(),
        ok: true,
        reason: Some("assumed_not_pregnant".into()),
        detail: Some(
            "assessed as not pregnant: the report's range depends on pregnancy and no pregnancy is \
             recorded; record a pregnancy to change this"
                .into(),
        ),
    }
}

/// What is known about a pregnancy on the stored date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pregnancy {
    /// A pregnancy the person recorded covers the date ([`pregnant_on`]). Its trimester is not known.
    Recorded,
    /// Known not pregnant: the profile's sex at birth is male.
    No,
    /// Nothing recorded either way.
    Unknown,
}

/// Everything a reference band is picked by, derived once from the timing the row will be stored
/// with: the calendar date readers will see, the known sex, and the age on that date. Fields are
/// private and the only constructor takes the stored timing, so no writer can judge a result on
/// one date or sex and store another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JudgingContext {
    timing: EffectiveTiming,
    sex: Option<&'static str>,
    age: Option<Age>,
    pregnancy: Pregnancy,
}

impl JudgingContext {
    /// A delegated review must not reveal changes to private profile facts through range selection.
    pub fn for_normalization(
        timing: EffectiveTiming,
        sex: Option<&str>,
        birth: Option<NaiveDate>,
        reviewer: Option<&Permission>,
    ) -> Self {
        if reviewer.is_some_and(|permission| !permission.can_manage()) {
            Self::new(timing, None, None)
        } else {
            Self::new(timing, sex, birth)
        }
    }

    pub fn new(timing: EffectiveTiming, sex_at_birth: Option<&str>, birth_date: Option<NaiveDate>) -> Self {
        let sex = known_sex(sex_at_birth);
        JudgingContext {
            timing,
            sex,
            // a birth date after the stored date is an unknown age, as a missing one is
            age: birth_date.and_then(|b| Age::on(b, timing.calendar_date())),
            pregnancy: if sex == Some("male") {
                Pregnancy::No
            } else {
                Pregnancy::Unknown
            },
        }
    }

    /// This context for a person whose recorded pregnancy covers the stored date, or not. It never
    /// changes a judgement for a person whose sex at birth is male: such results are shown to every
    /// reader as judged ([`pregnancy_band_could_judge`]), so a pregnancy recorded on that profile
    /// must not be readable from them.
    #[must_use]
    pub fn with_pregnancy(mut self, pregnant: bool) -> Self {
        if self.pregnancy == Pregnancy::No {
            return self;
        }
        if pregnant {
            self.pregnancy = Pregnancy::Recorded;
        } else if self.pregnancy == Pregnancy::Recorded {
            self.pregnancy = Pregnancy::Unknown;
        }
        self
    }

    /// This context with the profile's reproductive facts, or as if no pregnancy were recorded
    /// (`false`). Every stored row is judged with `false`, so no row depends on a pregnancy
    /// (issue 517). With `true` a judgement is only shown, as a warning or a check, to a writer who
    /// may read those facts.
    #[must_use]
    pub fn with_reproductive_facts(self, readable: bool) -> Self {
        if readable { self } else { self.with_pregnancy(false) }
    }

    /// The context for `timing` with the profile's facts, its recorded pregnancies included.
    pub async fn of_profile(
        conn: &mut PgConnection,
        profile_id: Uuid,
        timing: EffectiveTiming,
        sex_at_birth: Option<&str>,
        birth_date: Option<NaiveDate>,
    ) -> Result<Self> {
        let pregnant = pregnant_on(conn, profile_id, timing.calendar_date()).await?;
        Ok(Self::new(timing, sex_at_birth, birth_date).with_pregnancy(pregnant))
    }

    /// The context a normalization judges with: the profile's facts, a recorded pregnancy included,
    /// unless a delegated reviewer normalizes the row, who learns no sex or age through the range
    /// picked ([`Self::for_normalization`]). Whether the reviewer may be shown what the pregnancy
    /// means is the caller's to say ([`Self::with_reproductive_facts`]).
    pub async fn for_review(
        conn: &mut PgConnection,
        profile_id: Uuid,
        timing: EffectiveTiming,
        sex_at_birth: Option<&str>,
        birth_date: Option<NaiveDate>,
        reviewer: Option<&Permission>,
    ) -> Result<Self> {
        if reviewer.is_some_and(|permission| !permission.can_manage()) {
            let ctx = Self::for_normalization(timing, sex_at_birth, birth_date, reviewer);
            // a pregnancy recorded on a male profile judges nothing, whoever reviews
            if known_sex(sex_at_birth) == Some("male") {
                return Ok(ctx);
            }
            return Ok(ctx.with_pregnancy(pregnant_on(conn, profile_id, timing.calendar_date()).await?));
        }
        Self::of_profile(conn, profile_id, timing, sex_at_birth, birth_date).await
    }

    /// True when a pregnancy the person recorded covers the stored date.
    pub fn pregnant(&self) -> bool {
        self.pregnancy == Pregnancy::Recorded
    }

    /// What is known about a pregnancy on the stored date.
    pub fn pregnancy(&self) -> Pregnancy {
        self.pregnancy
    }

    /// Whether `bands` cannot be judged for this person: the report prints a range for pregnancy and
    /// a recorded pregnancy covers the date, but no trimester is known here, so neither a pregnancy
    /// band nor the general band is valid evidence (issue 432). The result stays unassessed.
    pub fn pregnancy_bands_unjudged(&self, bands: &[RefRange]) -> bool {
        self.pregnant() && bands.iter().any(crate::text::is_pregnancy_band)
    }

    /// Whether picking from `bands` assumes this person is not pregnant: the report prints a range
    /// for pregnancy and nothing records whether she is. The general band is picked, and the check
    /// says so, so the reader can record a pregnancy to change it.
    pub fn assumes_not_pregnant(&self, bands: &[RefRange]) -> bool {
        self.pregnancy == Pregnancy::Unknown && bands.iter().any(crate::text::is_pregnancy_band)
    }

    /// The context a row stored with `timing` is judged in: the profile's sex and birth date, and
    /// never a recorded pregnancy ([`Self::with_reproductive_facts`]).
    pub async fn load(conn: &mut PgConnection, profile_id: Uuid, timing: EffectiveTiming) -> Result<Self> {
        let prof = profile(conn, profile_id).await?;
        Ok(Self::new(timing, prof.sex_at_birth.as_deref(), prof.birth_date))
    }

    /// The timing this context was derived from: commit with exactly this.
    pub fn timing(&self) -> EffectiveTiming {
        self.timing
    }

    /// The calendar date the row will be stored on, and judged on.
    pub fn date(&self) -> NaiveDate {
        self.timing.calendar_date()
    }

    pub fn sex(&self) -> Option<&'static str> {
        self.sex
    }

    /// The age in completed years on the stored date.
    pub fn age(&self) -> Option<i32> {
        self.age.map(|a| a.in_years())
    }

    /// The age on the stored date at every precision a band's age bound can be given in (years,
    /// months, days), so a band given in months is placed by the age in months.
    pub fn age_at_precision(&self) -> Option<&Age> {
        self.age.as_ref()
    }
}

/// One printed lab row to an ObservationIn plus every validator result (dimension, plausibility,
/// flag mismatch, range parse, duplicate, conflict). The caller adds grounding and identity checks
/// and routes the row through `core::review::route_fact`.
pub async fn normalize_row(conn: &mut PgConnection, row: &RowIn<'_>) -> Result<Normalized> {
    let (normalized, _) = normalize_with_previous(conn, row, None, None, None, false, false, None, None, false).await?;
    Ok(normalized)
}

/// [`normalize_row`] for a row an agent proposes. The checks compare it only with the results `reader`
/// may read. The second list is for the reviewer (issue 550): the checks for all the results the row
/// matches, the one that counts first. A reviewer is told of the first one they may read, as if no other were on
/// file. It is empty when the row matches nothing else than what `reader` is told of.
pub async fn normalize_proposed_row(
    conn: &mut PgConnection,
    row: &RowIn<'_>,
    reader: &Permission,
) -> Result<(Normalized, Vec<Check>)> {
    let (mut normalized, matches) =
        normalize_with_previous(conn, row, None, None, None, false, false, None, None, false).await?;
    let Some(at) = normalized.checks.iter().position(|check| compares(&check.name)) else {
        return Ok((normalized, Vec::new()));
    };
    let shown = first_readable(&matches, Some(reader));
    normalized.checks.retain(|check| !compares(&check.name));
    let known = shown.iter().len();
    normalized.checks.splice(at..at, shown);
    let for_reviewer = if matches.len() == known {
        Vec::new()
    } else {
        matches.into_iter().map(|found| found.check).collect()
    };
    Ok((normalized, for_reviewer))
}

/// Whether a check of this name compares a row with the accepted results.
fn compares(name: &str) -> bool {
    matches!(name, "duplicate" | "conflict")
}

/// Whether a check of this name can tell of a stored result: one that compares the row with the accepted
/// results, or the PDF import's `edition` check, which compares it with an earlier report of the sample.
pub fn matches_result(name: &str) -> bool {
    compares(name) || name == "edition"
}

/// The stored result a check of a held row names ([`matches_result`]): the detail ends with its id. An id
/// anywhere else is part of a value the detail quotes.
pub fn matched_result(name: &str, detail: Option<&str>) -> Option<Uuid> {
    let detail = detail.filter(|_| matches_result(name))?;
    let detail = detail.strip_suffix(')').unwrap_or(detail);
    let id = detail.len().checked_sub(uuid::fmt::Hyphenated::LENGTH)?;
    Uuid::parse_str(detail.get(id..)?).ok()
}

/// [`matched_result`] of a check as it is stored.
pub fn matched_observation(check: &Value) -> Option<Uuid> {
    matched_result(check["name"].as_str()?, check["detail"].as_str())
}

/// What the check of a copy's row says when the original has no result for it. There is none to name: the original
/// itself is found by [`copied_files`].
pub const COPY_ROW_UNMATCHED: &str = "the original report has no stored result for this row";

/// The files each of `documents` is a copy of, on any profile of the household: (document, earlier file). The import
/// keeps no link to them, so they are recognised as it did, by the same page layers (`matching_copies` of the import).
pub async fn copied_files(conn: &mut PgConnection, documents: &[Uuid]) -> Result<Vec<(Uuid, Uuid)>> {
    if documents.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_as(
        // the first page finds the few files to compare in full
        "select c.id, d.id from document c \
           join document_page mine on mine.document_id = c.id and mine.page_no = 1 \
           join document_page theirs on theirs.page_no = 1 and theirs.words_blob = mine.words_blob \
           join document d on d.id = theirs.document_id and d.household_id = c.household_id and d.id <> c.id \
             and d.pages = c.pages and d.created_at <= c.created_at \
         where c.id = any($1) and c.pages > 0 \
           and (select count(*) from document_page a join document_page b on a.page_no = b.page_no \
                where a.document_id = c.id and b.document_id = d.id \
                  and a.words_blob = b.words_blob and a.phash is not distinct from b.phash) = c.pages",
    )
    .bind(documents)
    .fetch_all(conn)
    .await?)
}

/// Whether `reader` may be shown a check that speaks of a stored result without naming it. The PDF import wrote
/// them so before issue 551: a `duplicate` or a `conflict` may be about any result of the analyte within a day
/// of the held `observation`, so the reader must be allowed to read them all. Where none is left there, and
/// for an `edition` check, nothing says which result was meant: only a reader of every result of the category
/// is shown it. That holds for [`COPY_ROW_UNMATCHED`] too, which would otherwise tell by its absence that there is
/// one. It shows only while a file with the same pages opens to the reader.
pub async fn unnamed_match_readable<R: ResultReader>(
    conn: &mut PgConnection,
    reader: &R,
    observation: &Value,
    check: &Value,
) -> Result<bool> {
    let category = observation["category"].as_str().unwrap_or("laboratory");
    let reads_all = reader.reads_sensitive(ownhealth_core::observations::category_scope(category));
    if check["name"] == "edition" {
        if !reads_all || check["detail"] != COPY_ROW_UNMATCHED {
            return Ok(reads_all);
        }
        // the check tells that there was an original: who may open a file with these pages is told, on whichever
        // profile it is (issue 636)
        let document = observation["document_id"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok());
        for (_, original) in copied_files(&mut *conn, document.as_slice()).await? {
            if reader.opens_file(&mut *conn, original).await? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    let at = observation["effective_at"].as_str();
    let (Some(group), Some(at)) = (
        observation["alias_group"].as_str(),
        at.and_then(|at| ownhealth_core::pyjson::parse_datetime(at).ok()),
    ) else {
        return Ok(reads_all);
    };
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "select id from observation where profile_id = $1 and alias_group = $2 \
         and abs((effective_at at time zone 'UTC')::date - ($3 at time zone 'UTC')::date) <= 1",
    )
    .bind(reader.profile_id())
    .bind(group)
    .bind(at)
    .fetch_all(&mut *conn)
    .await?;
    if ids.is_empty() {
        return Ok(reads_all);
    }
    observations_readable(conn, reader, &ids).await
}

/// Whether `reader` may read all of these results of the profile, each in its later versions too: one marked
/// sensitive since is sensitive. A result whose file is on another profile now was withdrawn here when the file
/// moved: only who opens the file there still reads it (issue 621).
pub async fn observations_readable<R: ResultReader>(conn: &mut PgConnection, reader: &R, ids: &[Uuid]) -> Result<bool> {
    Ok(unreadable_observations(conn, reader, ids).await?.is_empty())
}

/// Those of these results that `reader` may not read ([`observations_readable`]), an unknown one among them. A result
/// whose file moved to another profile shows only to who may open that file there. One that is no longer on file and has
/// lost its file shows to nobody ([`results_without_their_file`]).
pub async fn unreadable_observations<R: ResultReader>(
    conn: &mut PgConnection,
    reader: &R,
    ids: &[Uuid],
) -> Result<HashSet<Uuid>> {
    let lines = result_lines(&mut *conn, ids).await?;
    let mut unreadable: HashSet<Uuid> = ids.iter().copied().filter(|id| !lines.contains_key(id)).collect();
    let mut opens: HashMap<Uuid, bool> = HashMap::new();
    for (named, line) in lines {
        let readable = line.iter().filter(|version| version.depth >= 0).all(|version| {
            version.profile_id == reader.profile_id() && may_compare(reader, &version.category, &version.sensitivity)
        });
        if !readable || lost_its_file(&line) {
            unreadable.insert(named);
            continue;
        }
        let Some(file) = moved_file(&line) else {
            continue;
        };
        let open = match opens.get(&file) {
            Some(open) => *open,
            None => {
                let open = reader.opens_file(&mut *conn, file).await?;
                opens.insert(file, open);
                open
            }
        };
        if !open {
            unreadable.insert(named);
        }
    }
    Ok(unreadable)
}

/// Among these results, those that came from a file, are no longer on file and have lost the link to it. Such a result
/// stays in the history when its file is deleted, and nothing says any more whether that file had moved to another
/// profile first. So it counts as one of a file nobody may open (issue 636).
pub async fn results_without_their_file(conn: &mut PgConnection, ids: &[Uuid]) -> Result<HashSet<Uuid>> {
    let lines = result_lines(conn, ids).await?;
    Ok(lines
        .into_iter()
        .filter(|(_, line)| lost_its_file(line))
        .map(|(named, _)| named)
        .collect())
}

/// One version of a result, seen from the version that was asked for.
#[derive(sqlx::FromRow)]
struct LineVersion {
    named: Uuid,
    /// 0 for the version asked for, above it for the later ones, below it for the earlier ones.
    depth: i32,
    profile_id: Uuid,
    category: String,
    sensitivity: Vec<String>,
    /// Whether this version is on file: neither replaced nor withdrawn.
    live: bool,
    /// Whether its source is a file, or cited one that is deleted now.
    from_file: bool,
    file: Option<Uuid>,
    /// Whether that file is on another profile now.
    moved: bool,
}

/// Every version of each of these results, by the id asked for.
async fn result_lines(conn: &mut PgConnection, ids: &[Uuid]) -> Result<HashMap<Uuid, Vec<LineVersion>>> {
    let mut lines: HashMap<Uuid, Vec<LineVersion>> = HashMap::new();
    if ids.is_empty() {
        return Ok(lines);
    }
    let versions: Vec<LineVersion> = sqlx::query_as(
        "with recursive line (named, id, depth) as ( \
           select id, id, 0 from observation where id = any($1) \
           union \
           select line.named, next.id, next.depth from line cross join lateral ( \
             select o.id, line.depth + 1 as depth from observation o where o.supersedes = line.id and line.depth >= 0 \
             union all \
             select o.supersedes, line.depth - 1 from observation o \
               where o.id = line.id and o.supersedes is not null and line.depth <= 0) next) \
         select line.named, line.depth, o.profile_id, o.category, o.sensitivity, \
           o.status in ('current', 'provisional') as live, \
           coalesce(s.kind in ('document_region', 'fhir_import') or s.document_detached, false) as from_file, \
           d.id as file, \
           d.id is not null and d.profile_id is distinct from o.profile_id as moved \
         from line join observation o on o.id = line.id left join src s on s.id = o.src_id \
           left join document d on d.id = coalesce(o.document_id, s.document_id) \
         order by line.named, line.depth",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?;
    for version in versions {
        lines.entry(version.named).or_default().push(version);
    }
    Ok(lines)
}

/// The version whose file the one asked for came from: itself, or, when it is no longer on file and has no file of its
/// own, a correction by hand, the nearest one it replaced that came from a file. An earlier one does not answer for it.
fn origin(line: &[LineVersion]) -> Option<&LineVersion> {
    let live = line.iter().any(|version| version.depth == 0 && version.live);
    let lowest = if live { 0 } else { i32::MIN };
    line.iter()
        .rev()
        .find(|version| (lowest..=0).contains(&version.depth) && (version.from_file || version.file.is_some()))
}

fn lost_its_file(line: &[LineVersion]) -> bool {
    let live = line.iter().any(|version| version.depth == 0 && version.live);
    !live && origin(line).is_some_and(|version| version.file.is_none())
}

/// The file the version asked for came from, when it is on another profile now.
fn moved_file(line: &[LineVersion]) -> Option<Uuid> {
    origin(line).filter(|version| version.moved)?.file
}

fn may_compare<R: ResultReader>(reader: &R, category: &str, sensitivity: &[String]) -> bool {
    let scope = ownhealth_core::observations::category_scope(category);
    reader.reads(scope) && (sensitivity.is_empty() || reader.reads_sensitive(scope))
}

/// Normalize a lab PDF row, including literal values printed for qualitative analytes.
pub async fn normalize_pdf_row(conn: &mut PgConnection, row: &RowIn<'_>) -> Result<Normalized> {
    let (normalized, _) = normalize_with_previous(conn, row, None, None, None, true, false, None, None, false).await?;
    Ok(normalized)
}

/// The checks for every accepted result a lab PDF row repeats or contradicts, of which [`normalize_pdf_row`] gives
/// the first one only.
pub async fn pdf_row_matches(conn: &mut PgConnection, row: &RowIn<'_>) -> Result<Vec<Check>> {
    let (_, matches) = normalize_with_previous(conn, row, None, None, None, true, false, None, None, false).await?;
    Ok(matches.into_iter().map(|found| found.check).collect())
}

/// The lab of a stored row's report. A correction keeps its report, so it resolves an unmapped
/// name with this lab, as the import and rederive do; otherwise it lands in another trend series.
pub async fn report_provider(conn: &mut PgConnection, document_id: Option<Uuid>) -> Result<Option<String>> {
    Ok(match document_id {
        Some(id) => sqlx::query_scalar("select provider_name from document where id = $1")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
            .flatten(),
        None => None,
    })
}

/// The language a report's printed range is read in: its document's, else English.
pub async fn range_language(conn: &mut PgConnection, document_id: Option<Uuid>) -> Result<&'static str> {
    let doc_lang: Option<String> = match document_id {
        Some(id) => sqlx::query_scalar("select language from document where id = $1")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
            .flatten(),
        None => None,
    };
    Ok(known_lang(doc_lang.as_deref()))
}

/// True when `obs_id` or any observation it superseded came from `fhir_import`, so its stored
/// numeric reference bounds are received truth and must never be re-picked from printed text.
pub async fn has_fhir_bounds(conn: &mut PgConnection, obs_id: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "with recursive chain (id, src_id, supersedes) as ( \
             select id, src_id, supersedes from observation where id = $1 \
             union \
             select p.id, p.src_id, p.supersedes from observation p join chain c on p.id = c.supersedes \
         ) \
         select exists (select 1 from chain c join src s on s.id = c.src_id where s.kind = 'fhir_import')",
    )
    .bind(obs_id)
    .fetch_one(&mut *conn)
    .await?)
}

/// The rows a stored observation's timing came from: itself, and each row it superseded for as long
/// as the instant and its zone stayed the same. `$1` is the observation's id.
const SAME_TIMING_CHAIN: &str = "with recursive chain (id, src_id, supersedes, effective_at, off) as ( \
         select id, src_id, supersedes, effective_at, effective_offset_minutes from observation \
         where id = $1 and effective_precision = 'exact' \
         union \
         select p.id, p.src_id, p.supersedes, p.effective_at, p.effective_offset_minutes \
         from observation p join chain c on p.id = c.supersedes \
         where p.effective_precision = 'exact' and p.effective_at = c.effective_at \
           and p.effective_offset_minutes is not distinct from c.off \
     )";

/// True when `obs_id`'s exact time is a FHIR measurement instant: it, or a row it corrected without
/// moving that time, came from `fhir_import`. A value-only correction keeps the instant it was sent
/// with, so duplicates are still matched by instant, never by wall clock (#433).
pub async fn fhir_timing(conn: &mut PgConnection, obs_id: Uuid) -> Result<bool> {
    // only constant text is formatted in: the id is bound
    Ok(sqlx::query_scalar(AssertSqlSafe(format!(
        "{SAME_TIMING_CHAIN} select exists (select 1 from chain c join src s on s.id = c.src_id \
         where s.kind = 'fhir_import')"
    )))
    .bind(obs_id)
    .fetch_one(&mut *conn)
    .await?)
}

/// Whether a row keeps the exact time, zone included, of the stored row it corrects.
fn same_instant(timing: EffectiveTiming, old: &Observation) -> bool {
    timing.precision() == ownhealth_core::observations::EffectivePrecision::Exact
        && old.effective_precision == "exact"
        && timing.at() == old.effective_at
        && old.effective_offset_minutes == i16::try_from(timing.at().offset().local_minus_utc() / 60).ok()
}

/// Whether a stored row's code came from its source: a structured import, or a FHIR file a person
/// accepted. Replay and corrections keep such a code, and the method it names, as received.
pub fn received(accepted_by: &str, src_kind: Option<&str>) -> bool {
    accepted_by == "import" || src_kind == Some("fhir_import")
}

/// [`received`] for a stored row, reading the kind of its source.
pub async fn row_received(conn: &mut PgConnection, row: &Observation) -> Result<bool> {
    if received(&row.accepted_by, None) {
        return Ok(true);
    }
    let kind: Option<String> = sqlx::query_scalar("select kind from src where id = $1")
        .bind(&row.src_id)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(received(&row.accepted_by, kind.as_deref()))
}

/// Normalize edited measurement fields using the stored parse for any unchanged value or range.
/// A validated value or ordinal-code edit can supply a fresh parse.
pub async fn normalize_correction(
    conn: &mut PgConnection,
    row: &RowIn<'_>,
    previous: &Observation,
    corrected_value: Option<ParsedValue>,
) -> Result<Normalized> {
    normalize_correction_edited(conn, row, previous, corrected_value, false).await
}

/// Like [`normalize_correction`], with `loinc_edited` telling whether the caller explicitly edited
/// (including cleared) `loinc`, so clearing a pinned LOINC drops `keep_identity`. It judges without a
/// recorded pregnancy, as every stored row is judged (issue 517).
pub async fn normalize_correction_edited(
    conn: &mut PgConnection,
    row: &RowIn<'_>,
    previous: &Observation,
    corrected_value: Option<ParsedValue>,
    loinc_edited: bool,
) -> Result<Normalized> {
    let (normalized, _) = normalize_with_previous(
        conn,
        row,
        Some(previous),
        corrected_value,
        None,
        false,
        loinc_edited,
        None,
        None,
        false,
    )
    .await?;
    Ok(normalized)
}

/// Normalize a row a structured source sent (FHIR): its value and its numeric reference bounds are
/// the received ones, so it is judged on exactly what it stores.
pub async fn normalize_received_row(
    conn: &mut PgConnection,
    row: &RowIn<'_>,
    received: &crate::Received,
    reviewer: Option<&Permission>,
) -> Result<Normalized> {
    normalize_received_row_with_facts(conn, row, received, reviewer, false).await
}

/// Like [`normalize_received_row`], with `reproductive_facts` true judging with a recorded
/// pregnancy too: for the checks a reviewer who may read it is shown, never for a stored row.
pub async fn normalize_received_row_with_facts(
    conn: &mut PgConnection,
    row: &RowIn<'_>,
    received: &crate::Received,
    reviewer: Option<&Permission>,
    reproductive_facts: bool,
) -> Result<Normalized> {
    // the printed text still says whether it reads two ways ("1.200" in a Spanish resource)
    let printed = parse_value(row.printed_value, known_lang(Some(row.lang)), row.printed_unit)?;
    let value = ParsedValue {
        printed: row.printed_value.to_string(),
        value: received.value_num,
        comparator: received.value_cmp.clone(),
        text_code: received.value_code.clone(),
        reason: printed.reason,
    };
    let (normalized, _) = normalize_with_previous(
        conn,
        row,
        None,
        Some(value),
        Some(received),
        false,
        false,
        received.value_ucum.as_deref(),
        reviewer,
        reproductive_facts,
    )
    .await?;
    Ok(normalized)
}

/// The normalized row, and every accepted result it matches ([`accepted_matches`]).
#[allow(clippy::too_many_arguments)]
async fn normalize_with_previous(
    conn: &mut PgConnection,
    row: &RowIn<'_>,
    previous: Option<&Observation>,
    corrected_value: Option<ParsedValue>,
    received: Option<&crate::Received>,
    pdf: bool,
    loinc_edited: bool,
    unit_ucum: Option<&str>,
    reviewer: Option<&Permission>,
    reproductive_facts: bool,
) -> Result<(Normalized, Vec<AcceptedMatch>)> {
    // a regional tag (`es-ES`, `es-419`) reads as its language, as the judge and rederive read it
    let row = &RowIn {
        lang: known_lang(Some(row.lang)),
        ..row.clone()
    };
    let prof = profile(&mut *conn, row.profile_id).await?;
    let unchanged_value = previous.filter(|old| corrected_value.is_none() && old.printed_value == row.printed_value);
    let pv = if let Some(parsed) = corrected_value {
        parsed
    } else if let Some(old) = unchanged_value {
        ParsedValue {
            printed: old.printed_value.clone(),
            value: old.value_num,
            comparator: old.value_cmp.clone(),
            text_code: old.value_code.clone(),
            reason: None,
        }
    } else {
        parse_value(row.printed_value, row.lang, row.printed_unit)?
    };
    let mut checks: Vec<Check> = Vec::new();
    let value_is_range = looks_like_range(row.printed_value);
    let is_titre = crate::text::printed_titre(row.printed_value).is_some();
    if let Some(reason) = &pv.reason
        && (!pdf || !value_is_range)
    {
        checks.push(fail(
            "value",
            reason,
            format!(
                "the value {} reads two ways in a {} report",
                py_repr(row.printed_value),
                row.lang
            ),
        ));
    }
    if value_is_range {
        checks.push(fail(
            "value_is_range",
            "value_is_range",
            format!("the value {} looks like a range", py_repr(row.printed_value)),
        ));
    } else if !pdf
        && pv.value.is_none()
        && crate::text::known_text_code(pv.text_code.as_deref(), pv.value, Some(row.printed_value)).is_none()
        && !is_titre
    {
        checks.push(fail(
            "value",
            "implausible",
            format!("no number or known result in {}", py_repr(row.printed_value)),
        ));
    }

    let printed_range = row.printed_range.filter(|r| !r.is_empty());
    let ctx = JudgingContext::for_review(
        &mut *conn,
        row.profile_id,
        row.timing,
        prof.sex_at_birth.as_deref(),
        prof.birth_date,
        reviewer,
    )
    .await?
    .with_reproductive_facts(reproductive_facts);
    let literal_result = pdf && is_literal_result(row.printed_value);
    // Even a replacement range is copied from the report. Only an unchanged range reuses
    // stored bounds and basis. Without a report, use the entry language.
    let kept_range = previous.filter(|old| old.printed_ref_range.as_deref().filter(|r| !r.is_empty()) == printed_range);
    let range_lang = match previous.and_then(|old| old.document_id) {
        Some(id) => range_language(&mut *conn, Some(id)).await?,
        None => row.lang,
    };
    let prev_basis = match previous {
        Some(old) => Some(stored_basis(&mut *conn, old).await?),
        None => None,
    };
    let renamed = previous
        .is_some_and(|old| !ownhealth_core::observations::same_printed_name(&old.printed_name, row.printed_name));
    let identity_changed = previous.is_some_and(|old| {
        renamed
            || (loinc_edited && old.loinc.as_deref() != row.loinc)
            || row.loinc.is_some_and(|l| old.loinc.as_deref() != Some(l))
    });
    let keep_prev_identity = prev_basis.as_ref().is_some_and(|b| b.keep_identity) && !identity_changed;
    // a correction passes the stored method back: one an alias, a name word or a unit note gave is
    // derived again from the corrected inputs, never taken as the source's (issue 397)
    let inherited_derived = prev_basis.as_ref().is_some_and(|b| b.method_derived)
        && previous.is_some_and(|old| old.method.as_deref() == row.method);
    let source_method = if inherited_derived { None } else { row.method };
    // the code passed back with an inherited method is the stored one, not a code someone gave now
    let given_code = if inherited_derived && !loinc_edited {
        None
    } else {
        row.loinc
    };
    let prev_reexpressed = prev_basis.as_ref().is_some_and(|b| b.reexpressed);
    let prev_unit_cleared = prev_basis.as_ref().is_some_and(|b| b.unit_cleared);
    let kept_with_basis = match (kept_range, prev_basis) {
        (Some(old), Some(b)) => Some((old, b)),
        _ => None,
    };
    let prev_source_ucum = match previous {
        Some(old) if old.printed_unit.as_deref() == row.printed_unit => stored_value_ucum(&mut *conn, old).await?,
        _ => None,
    };
    // judged as the row will be stored: the value it stores, in the unit saved now, with the range
    // read on the basis it is stored with (see `RangeInput`); a correction that keeps its range
    // keeps its range's basis, while a replacement range is read freshly
    let mut basis = match (&kept_with_basis, received) {
        (Some((_, b)), _) => b.clone(),
        // received bounds are on the scale of the unit sent with them, else on the value's
        // (unless the exported range carried `REF_BASIS_UNITLESS_EXTENSION`)
        (None, Some(rc)) => {
            let value_unit = crate::units::unit_of(rc.value_ucum.as_deref(), rc.printed_unit.as_deref());
            let bounds = rc.ref_low.is_some() || rc.ref_high.is_some();
            let mut b = if rc.scale_conflict && rc.bounds_unit.is_none() {
                read_basis(
                    BoundsSource::Received,
                    UnitInput::from_stored(value_unit.as_deref()),
                    row.lang,
                )
            } else {
                let unit = if rc.unitless_bounds {
                    None
                } else {
                    rc.bounds_unit
                        .clone()
                        .filter(|_| bounds || rc.scale_conflict)
                        .or(value_unit)
                };
                read_basis(
                    BoundsSource::Received,
                    UnitInput::from_stored(unit.as_deref()),
                    row.lang,
                )
            };
            if rc.inactive || (rc.scale_conflict && rc.bounds_unit.is_none()) {
                b.inactive = true;
            }
            b.carried_ucum = carried_ucum_for(rc.value_ucum.as_deref(), rc.printed_unit.as_deref());
            b.pregnancy_range_sent = rc.pregnancy_range_sent;
            b
        }
        (None, None) => read_basis(
            BoundsSource::Printed,
            UnitInput::from_pair(prev_source_ucum.as_deref(), row.printed_unit),
            range_lang,
        ),
    };
    if received.is_none() {
        basis.carried_ucum = carried_ucum_for(prev_source_ucum.as_deref(), row.printed_unit);
        basis.reexpressed = prev_reexpressed && basis.carried_ucum.is_some();
        basis.unit_cleared =
            prev_unit_cleared && basis.carried_ucum.is_none() && crate::units::is_absent_unit(row.printed_unit);
    }
    if identity_changed {
        basis.keep_identity = false;
    } else if keep_prev_identity {
        basis.keep_identity = true;
    }
    let stored = match (kept_with_basis, received) {
        (Some((old, _)), _) => {
            RangeInput::replacing_with_ucum(old, &basis, pv.value, prev_source_ucum.as_deref(), row.printed_unit)
        }
        (None, Some(rc)) => RangeInput::received(
            printed_range,
            rc.ref_low,
            rc.ref_high,
            rc.ref_applies.as_ref(),
            pv.value,
            rc.value_ucum.as_deref(),
            rc.printed_unit.as_deref(),
            &basis,
        ),
        (None, None) => RangeInput::fresh(
            printed_range,
            pv.value,
            prev_source_ucum.as_deref(),
            row.printed_unit,
            &basis,
        ),
    };
    let resolved = resolve_stored_range(&stored, &ctx)?;
    if let Some(c) = resolved.check() {
        checks.push(c.clone());
    }
    let range: Option<RefRange> = resolved.range().cloned();
    let explicit_unit = [
        received.and_then(|rc| rc.value_ucum.as_deref()),
        unit_ucum,
        prev_source_ucum.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|c| !c.is_empty());
    let mut input = DeriveIn {
        printed_name: row.printed_name,
        printed_unit: received.and_then(|rc| rc.printed_unit.as_deref()).or(row.printed_unit),
        unit_ucum: explicit_unit,
        value: pv.value,
        comparator: pv.comparator.as_deref(),
        text_code: pv.text_code.as_deref(),
        printed_value: Some(row.printed_value),
        range: range.as_ref(),
        printed_flag: row.printed_flag,
        lang: row.lang,
        specimen: row.specimen,
        method: source_method,
        provider: row.provider,
        // an inherited code an alias gave is derived again, as its method is (issue 397)
        loinc: given_code,
        household_id: prof.household_id,
        profile_id: Some(row.profile_id),
    };
    let (mut derived, _res, mut dchecks) = derive_measurement(Some(&mut *conn), &input, pdf).await?;
    // a correction keeps the code the result has where the new one would take it to another specimen
    if input.loinc.is_none()
        && let Some(kept) = previous.and_then(|old| old.loinc.as_deref())
        && resolve::leaves_specimen(
            row.specimen,
            Some(kept),
            derived.loinc.as_deref(),
            renamed.then_some(row.printed_name),
        )
    {
        input.loinc = Some(kept);
        (derived, _, dchecks) = derive_measurement(Some(&mut *conn), &input, pdf).await?;
        // a code that is not in the table names no specimen, and the result keeps the one it has
        derived.specimen = derived.specimen.or_else(|| row.specimen.map(String::from));
    }
    checks.extend(dchecks);
    let value_text = if let Some(old) = unchanged_value {
        old.value_text.clone()
    } else if pdf {
        let loinc = derived.loinc.as_ref().and_then(|code| tables::loinc_codes().get(code));
        let has_text = row.printed_value.chars().any(char::is_alphanumeric) && !row.printed_value.contains("(cid:");
        let qualitative = loinc.is_some_and(|code| matches!(code.scale.as_str(), "Ord" | "Nom"));
        let recognizable = pv.text_code.is_some() || literal_result;
        let text_allowed = match loinc {
            Some(code) if code.property == "Titr" => literal_result,
            Some(_) if qualitative => recognizable,
            Some(_) => false,
            None => recognizable,
        };
        let unparsed = pv.value.is_none() && pv.reason.is_none() && !value_is_range;
        // Derive already flags coded text on quantitative LOINCs.
        if (unparsed && !text_allowed && pv.text_code.is_none() && !is_titre)
            || (qualitative && pv.value.is_some() && pv.reason.is_none() && !recognizable)
        {
            checks.push(fail(
                "value",
                "implausible",
                format!("no number or known result in {}", py_repr(row.printed_value)),
            ));
        }
        (unparsed && text_allowed && has_text).then(|| row.printed_value.to_string())
    } else {
        (pv.text_code.is_some() || is_titre)
            .then(|| row.printed_value.trim().to_string())
            .filter(|s| crate::text::is_meaningful_text(s))
    };
    if keep_prev_identity && let Some(old) = previous {
        derived.loinc.clone_from(&old.loinc);
        derived.alias_group.clone_from(&old.alias_group);
        derived.method.clone_from(&old.method);
    }
    // A correction that keeps a FHIR reading's instant keeps its FHIR timing too (#433).
    let fhir = match previous {
        _ if received.is_some() => true,
        Some(old) if same_instant(row.timing, old) => fhir_timing(&mut *conn, old.id).await?,
        _ => false,
    };
    let matches = accepted_matches(&mut *conn, row, &derived, &pv, fhir).await?;
    checks.extend(first_readable(&matches, reviewer));
    let mut basis = resolved.basis().clone();
    if keep_prev_identity {
        basis.keep_identity = true;
    }
    // the method's origin: the source's, or one an alias, a name word or a unit note gave (issue 397)
    basis.method_derived =
        !basis.keep_method && method_was_derived(derived.method.as_deref(), source_method, given_code);
    let interpretation = stored_flag(derived.interpretation, &basis, row.printed_flag);
    let mut observation = ObservationIn {
        profile_id: row.profile_id,
        category: "laboratory".into(),
        source_kind: "clinical".into(),
        printed_name: row.printed_name.into(),
        printed_value: row.printed_value.into(),
        printed_unit: row.printed_unit.map(String::from),
        printed_ref_range: row.printed_range.map(String::from),
        printed_flag: row.printed_flag.map(String::from),
        value_num: pv.value,
        value_cmp: pv.comparator.clone(),
        value_text,
        value_code: pv.text_code.clone(),
        method: derived.method,
        // the bounds that judge the value are the bounds that are stored (`resolve_stored_range`)
        ref_low: resolved.ref_low(),
        ref_high: resolved.ref_high(),
        ref_applies: resolved.ref_applies(),
        ref_basis: Some(basis),
        specimen: derived.specimen,
        loinc: derived.loinc,
        alias_group: derived.alias_group,
        unit_ucum: derived.unit_ucum,
        value_canonical: derived.value_canonical,
        unit_canonical: derived.unit_canonical,
        interpretation,
        derivation_version: derivation_version(),
        effective_at: row.timing.at(),
        document_id: None,
        candidate_row_id: None,
        report_key: None,
        sensitivity: Vec::new(),
        fhir: None,
    };
    if keep_prev_identity {
        let value_unit = crate::units::unit_of(prev_source_ucum.as_deref(), row.printed_unit);
        derive_canonical_fields(&mut observation, value_unit)?;
    }
    Ok((Normalized { observation, checks }, matches))
}

#[derive(sqlx::FromRow)]
struct Accepted {
    id: Uuid,
    value_canonical: Option<Decimal>,
    unit_canonical: Option<String>,
    value_num: Option<Decimal>,
    unit_ucum: Option<String>,
    printed_unit: Option<String>,
    value_code: Option<String>,
    value_cmp: Option<String>,
    method: Option<String>,
    document_id: Option<Uuid>,
    category: String,
    sensitivity: Vec<String>,
}

/// The check for an accepted result that a row repeats or contradicts, with what says who may read that result.
struct AcceptedMatch {
    check: Check,
    category: String,
    sensitivity: Vec<String>,
}

impl AcceptedMatch {
    fn new(name: &str, detail: String, accepted: Accepted) -> Self {
        Self {
            check: fail(name, name, detail),
            category: accepted.category,
            sensitivity: accepted.sensitivity,
        }
    }
}

/// True when two units read on one scale: the same UCUM code, or codes of one dimension that convert
/// by a factor of exactly 1. Two units we cannot read are never the same scale.
fn one_scale(a_ucum: Option<&str>, a_printed: Option<&str>, b_ucum: Option<&str>, b_printed: Option<&str>) -> bool {
    match (
        crate::units::unit_of(a_ucum, a_printed),
        crate::units::unit_of(b_ucum, b_printed),
    ) {
        (Some(a), Some(b)) => crate::units::same_ucum_scale(&a, &b),
        _ => a_ucum.is_none() && b_ucum.is_none() && a_printed.is_none() && b_printed.is_none(),
    }
}

fn blank(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|s| !s.is_empty())
}

/// One fact from two sources (architecture.md, dedup): same alias group and collection, equal value, the
/// same comparator and the same method (both empty counts as equal), from another source. A direct
/// and a calculated LDL are two analytes, not a conflict; `<5` beside `5` is a conflict; rows of one
/// source are never merged. The match that counts comes first: a duplicate, else a conflict, else a
/// result this one cannot be compared with.
async fn accepted_matches(
    conn: &mut PgConnection,
    row: &RowIn<'_>,
    derived: &Derived,
    pv: &ParsedValue,
    fhir: bool,
) -> Result<Vec<AcceptedMatch>> {
    let (profile_id, effective_at, document_id) = (row.profile_id, row.timing.at(), row.document_id);
    // Two exact FHIR times match only by instant, also after a correction kept a FHIR row's instant
    // (the chain below, as `fhir_timing` reads it for the incoming row). Other sources also match by
    // the same wall-clock time when at least one side is stored at +00:00 (a PDF prints its time
    // without a zone and is stored there); two times with real, different zones never match by wall
    // clock. Any other pair matches by calendar day. A legacy row ('unspecified', on either side) has no zone, so no
    // day rule is right for it: it keeps the old rule, 24 hours either side of the incoming
    // instant, bound as fixed instants so the session's time zone never changes the window.
    let rows: Vec<Accepted> = sqlx::query_as(
        "select id, value_canonical, unit_canonical, value_num, unit_ucum, printed_unit, value_code, value_cmp, \
         method, document_id, category, sensitivity from observation \
         where profile_id = $1 and alias_group = $2 and status in ('current', 'provisional') \
         and superseded_at is null and case \
           when effective_precision = 'unspecified' or $4 = 'unspecified' then effective_at between $5 and $6 \
           when effective_precision = 'exact' and $4 = 'exact' then effective_at = $3 \
             or ((not $10 or not exists ( \
                 with recursive chain (id, src_id, supersedes, effective_at, off) as ( \
                   select observation.id, observation.src_id, observation.supersedes, observation.effective_at, \
                     observation.effective_offset_minutes \
                   union \
                   select p.id, p.src_id, p.supersedes, p.effective_at, p.effective_offset_minutes \
                   from observation p join chain c on p.id = c.supersedes \
                   where p.effective_precision = 'exact' and p.effective_at = c.effective_at \
                     and p.effective_offset_minutes is not distinct from c.off) \
                 select 1 from chain c join src s on s.id = c.src_id where s.kind = 'fhir_import')) \
               and (effective_offset_minutes = 0 or $9 = 0) \
               and (effective_at at time zone 'UTC') + effective_offset_minutes * interval '1 minute' = $7) \
           else effective_date = $8 end \
         order by effective_at, id",
    )
    .bind(profile_id)
    .bind(&derived.alias_group)
    .bind(effective_at)
    .bind(row.timing.precision().as_str())
    .bind(effective_at - Duration::hours(24))
    .bind(effective_at + Duration::hours(24))
    .bind(effective_at.naive_local())
    // the calendar date the row is stored with (a date-only row keeps its own)
    .bind(row.timing.calendar_date())
    .bind(effective_at.offset().local_minus_utc() / 60)
    .bind(fhir)
    .fetch_all(conn)
    .await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let tolerance = Decimal::new(1, 6);
    let (mut same, mut conflicts, mut uncertain) = (Vec::new(), Vec::new(), Vec::new());
    for r in rows {
        if blank(&r.method) != blank(&derived.method) {
            continue;
        }
        // two quantities compare only on one scale: canonical values in the same canonical unit, else
        // the values as printed when their units read on one scale
        let pair = match (derived.value_canonical, r.value_canonical) {
            (Some(a), Some(b)) if derived.unit_canonical.is_some() && derived.unit_canonical == r.unit_canonical => {
                Some((a, b))
            }
            _ => match (pv.value, r.value_num) {
                (Some(a), Some(b))
                    if one_scale(
                        derived.unit_ucum.as_deref(),
                        row.printed_unit.filter(|u| !u.trim().is_empty()),
                        blank(&r.unit_ucum),
                        blank(&r.printed_unit),
                    ) =>
                {
                    Some((a, b))
                }
                _ => None,
            },
        };
        let same_number = pair.is_some_and(|(a, b)| match (a.checked_sub(b), b.abs().checked_mul(tolerance)) {
            (Some(diff), Some(limit)) => diff.abs() <= limit,
            _ => false,
        });
        if pair.is_none() && pv.value.is_some() && (r.value_num.is_some() || r.value_canonical.is_some()) {
            let detail = format!(
                "another value for this analyte and day is accepted in a unit this one cannot be compared with ({})",
                r.id
            );
            uncertain.push(AcceptedMatch::new("conflict", detail, r));
            continue;
        }
        let same_code = pv
            .text_code
            .as_deref()
            .is_some_and(|c| !c.is_empty() && Some(c) == r.value_code.as_deref());
        if (same_number || same_code) && blank(&r.value_cmp) == pv.comparator.as_deref().filter(|c| !c.is_empty()) {
            if document_id.is_some() && r.document_id == document_id {
                continue; // the same source twice: never merged
            }
            let detail = format!("the same value is already accepted as observation {}", r.id);
            same.push(AcceptedMatch::new("duplicate", detail, r));
            continue;
        }
        let detail = format!("another value for this analyte and day is accepted ({})", r.id);
        conflicts.push(AcceptedMatch::new("conflict", detail, r));
    }
    same.extend(conflicts);
    same.extend(uncertain);
    Ok(same)
}

/// The check that counts for `reader`, or for a reader of every result: the first one of a result it may read.
fn first_readable(matches: &[AcceptedMatch], reader: Option<&Permission>) -> Option<Check> {
    matches
        .iter()
        .find(|found| reader.is_none_or(|reader| may_compare(reader, &found.category, &found.sensitivity)))
        .map(|found| found.check.clone())
}

// -------------------------------------------------------------------- aliases ----

#[derive(Debug, Clone, Default)]
pub struct AliasIn<'a> {
    pub household_id: Uuid,
    /// The one profile the alias is for; None shares it with the whole household.
    pub profile_id: Option<Uuid>,
    pub alias: &'a str,
    pub alias_group: &'a str,
    pub lang: Option<&'a str>,
    pub added_by: Option<Uuid>,
    pub unit: Option<&'a str>,
    pub specimen: Option<&'a str>,
    pub loinc: Option<&'a str>,
}

/// A household's own alias ("add alias" from the review queue). The group must be a curated one.
/// Python's `AliasError` is `Error::Invalid` here.
pub async fn add_alias(conn: &mut PgConnection, a: &AliasIn<'_>) -> Result<Uuid> {
    if !tables::groups().contains_key(a.alias_group) {
        return Err(Error::Invalid(format!(
            "unknown alias_group {}",
            py_repr(a.alias_group)
        )));
    }
    if let Some(l) = a.loinc.filter(|l| !l.is_empty())
        && tables::loinc_codes()
            .get(l)
            .is_none_or(|c| c.alias_group != a.alias_group)
    {
        return Err(Error::Invalid(format!("LOINC {l} is not a code of {}", a.alias_group)));
    }
    let norm = tables::fold(a.alias);
    if norm.is_empty() || tables::panels().contains(&norm) {
        return Err(Error::Invalid("a panel or category name cannot be an alias".into()));
    }
    Ok(sqlx::query_scalar(
        "insert into analyte_alias (household_id, alias, alias_norm, lang, alias_group, loinc, unit, specimen, \
         added_by, profile_id) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         on conflict (coalesce(household_id::text, ''), coalesce(profile_id::text, ''), alias_norm, \
         coalesce(lang, ''), coalesce(unit, ''), coalesce(specimen, '')) do update set \
         alias_group = excluded.alias_group, loinc = excluded.loinc, alias = excluded.alias, \
         added_by = excluded.added_by returning id",
    )
    .bind(a.household_id)
    .bind(a.alias)
    .bind(&norm)
    .bind(a.lang)
    .bind(a.alias_group)
    .bind(a.loinc)
    .bind(a.unit)
    .bind(a.specimen)
    .bind(a.added_by)
    .bind(a.profile_id)
    .fetch_one(conn)
    .await?)
}

// ------------------------------------------------------------------- rederive ----

#[derive(sqlx::FromRow)]
struct RederiveRow {
    #[sqlx(flatten)]
    o: Observation,
    doc_lang: Option<String>,
    provider_name: Option<String>,
    household_id: Uuid,
    sex_at_birth: Option<String>,
    birth_date: Option<NaiveDate>,
    src_kind: Option<String>,
    src_import_ref: Option<String>,
}

/// `_json`: decimals as their `str`, everything else as it is.
fn json_of_decimal(v: Option<Decimal>) -> Value {
    v.map_or(Value::Null, |d| Value::String(py_decimal_str(&d)))
}

fn json_of_str(v: &Option<String>) -> Value {
    v.as_ref().map_or(Value::Null, |s| Value::String(s.clone()))
}

/// The derived columns (and any re-picked reference band columns) that changed, as `[old, new]` pairs.
fn diff(o: &Observation, d: &Derived, r: &ResolvedRange, basis: &RefBasis) -> Map<String, Value> {
    let mut out = Map::new();
    let mut text = |k: &str, a: &Option<String>, b: &Option<String>| {
        if a != b {
            out.insert(k.into(), json!([json_of_str(a), json_of_str(b)]));
        }
    };
    text("loinc", &o.loinc, &d.loinc);
    let group = Some(o.alias_group.clone());
    text("alias_group", &group, &Some(d.alias_group.clone()));
    text("method", &o.method, &d.method);
    // A row stored before import read its code (`K/uL`) has the same unit as its canonical code.
    let stored_ucum = o.unit_ucum.as_deref().map(crate::units::received_code);
    text("unit_ucum", &stored_ucum, &d.unit_ucum);
    if o.value_canonical != d.value_canonical {
        out.insert(
            "value_canonical".into(),
            json!([json_of_decimal(o.value_canonical), json_of_decimal(d.value_canonical)]),
        );
    }
    let mut text = |k: &str, a: &Option<String>, b: &Option<String>| {
        if a != b {
            out.insert(k.into(), json!([json_of_str(a), json_of_str(b)]));
        }
    };
    text("unit_canonical", &o.unit_canonical, &d.unit_canonical);
    text("interpretation", &o.interpretation, &d.interpretation);
    if o.ref_low != r.ref_low() {
        out.insert(
            "ref_low".into(),
            json!([json_of_decimal(o.ref_low), json_of_decimal(r.ref_low())]),
        );
    }
    if o.ref_high != r.ref_high() {
        out.insert(
            "ref_high".into(),
            json!([json_of_decimal(o.ref_high), json_of_decimal(r.ref_high())]),
        );
    }
    // a stored basis rederive reads another way, its method's origin included. A legacy row has none
    // to compare: it gets one only when it says its range depends on a pregnancy, which a reader's
    // copy is judged by (`show_judgements`), or that its range judges nothing, which every reader must
    // be told even when the flag its lab sent stays the same (issue 532)
    match o.basis() {
        Some(stored) if stored != basis => {
            out.insert("ref_basis".into(), json!([stored, basis]));
        }
        None if basis.pregnancy_range_sent || basis.assumed_not_pregnant || basis.unfit || basis.inactive => {
            out.insert("ref_basis".into(), json!([null, basis]));
        }
        _ => {}
    }
    let old_applies = o.ref_applies.as_ref().and_then(non_empty_applies);
    if old_applies != r.ref_applies() {
        out.insert(
            "ref_applies".into(),
            json!([
                old_applies.unwrap_or(Value::Null),
                r.ref_applies().unwrap_or(Value::Null),
            ]),
        );
    }
    out
}

/// [`diff`] of a result that is left to a person. It keeps the unit exactly as it is stored, and an older spelling of
/// that unit is no change.
fn diff_with_stored_unit(
    stored: &Observation,
    derived: &mut Derived,
    r: &ResolvedRange,
    basis: &RefBasis,
) -> Map<String, Value> {
    derived.unit_ucum = stored.unit_ucum.as_deref().map(crate::units::received_code);
    let changed = diff(stored, derived, r, basis);
    derived.unit_ucum = stored.unit_ucum.clone();
    changed
}

/// The blood counts that may be cells counted in urine sediment: stored with that specimen, per field of a
/// microscope, or after a version with the code of the urine test. `$1` names a profile, or none for all. `named`
/// says that a notice lists the result for this reason already, under its id or that of a version it was derived
/// from again.
const SEDIMENT_ROWS: &str = "with recursive back(live, profile_id, src_id, urine, seen, id, supersedes, own) as ( \
   select o.id, o.profile_id, o.src_id, case o.loinc when '6690-2' then '5821-4' else '13945-1' end, \
     coalesce(o.specimen = 'Urine sed', false) or coalesce(o.unit_ucum = '/[HPF]', false), o.id, o.supersedes, true \
   from observation o \
   where o.status = 'current' and o.superseded_at is null and o.category = 'laboratory' \
     and o.loinc in ('6690-2', '789-8') and ($1::uuid is null or o.profile_id = $1) \
   union all \
   select b.live, b.profile_id, b.src_id, b.urine, coalesce(p.loinc = b.urine, false), p.id, p.supersedes, \
     b.own and p.src_id = b.src_id and coalesce(p.status_reason like 'rederive norm-%', false) \
   from back b cross join lateral \
     (select * from observation x where x.id = b.supersedes and x.profile_id = b.profile_id offset 0) p), \
 named as materialized ( \
   select distinct ri.profile_id, h->>'old' as id from review_item ri \
   cross join lateral jsonb_array_elements( \
     case when jsonb_typeof(ri.payload->'held') = 'array' then ri.payload->'held' else '[]'::jsonb end) h \
   where ri.kind = 'rederive_diff' and ($1::uuid is null or ri.profile_id = $1) \
     and h->>'reason' = 'specimen' and h->>'old' is not null) \
 select b.live, b.profile_id, count(n.id) > 0 as named from back b \
 left join named n on b.own and n.profile_id = b.profile_id and n.id = b.id::text \
 group by b.live, b.profile_id having bool_or(b.seen)";

/// Those of [`SEDIMENT_ROWS`] whose history proves that a re-derivation made the blood count, with the code of the
/// urine test: an earlier version has it, per field, only re-derivations came after, and no person chose, accepted,
/// matched or typed the result again since. A hand entry of a stored result leaves only a link, as a match with an
/// archive does.
const SEDIMENT_PROOF: &str = "with recursive back as ( \
   select o.id as live, o.profile_id, case o.loinc when '6690-2' then '5821-4' else '13945-1' end as urine, \
     o.id, o.supersedes, o.src_id, o.printed_name, o.printed_value, o.printed_unit, o.accepted_by, o.reviewed_by, \
     false as found \
   from observation o \
   where o.status = 'current' and o.superseded_at is null and o.category = 'laboratory' \
     and o.loinc in ('6690-2', '789-8') and ($1::uuid is null or o.profile_id = $1) \
     and not coalesce((o.ref_basis->>'keep_identity')::boolean, false) \
   union all \
   select b.live, b.profile_id, b.urine, p.id, p.supersedes, b.src_id, b.printed_name, b.printed_value, \
     b.printed_unit, b.accepted_by, b.reviewed_by, coalesce(p.loinc = b.urine and p.unit_ucum = '/[HPF]', false) \
   from back b cross join lateral \
     (select * from observation x where x.id = b.supersedes and x.profile_id = b.profile_id offset 0) p \
   where not b.found and p.status_reason like 'rederive norm-%' \
     and not coalesce((p.ref_basis->>'keep_identity')::boolean, false) \
     and (p.src_id, p.printed_name, p.printed_value, p.printed_unit, p.accepted_by, p.reviewed_by) \
       is not distinct from \
       (b.src_id, b.printed_name, b.printed_value, b.printed_unit, b.accepted_by, b.reviewed_by)) \
 select u.live, u.urine from back u \
 where u.found \
   and not exists (select 1 from back b join review_item ri on ri.status = 'accepted' \
       and ri.profile_id = b.profile_id and b.id = any(ri.result_ids) \
     where b.live = u.live and not b.found) \
   and not exists (select 1 from back b join observation_link l on l.observation_id = b.id \
       join src s on s.id = l.src_id \
     where b.live = u.live and not b.found and s.actor_kind = 'user' \
       and (s.kind = 'manual' or s.import_ref like 'archive:%') \
       and not exists (select 1 from observation_link e where e.observation_id = u.id and e.src_id = l.src_id))";

/// [`SEDIMENT_ROWS`] of `profile_id`, or of every profile: the result, its profile, and whether a notice names it.
async fn sediment_rows(conn: &mut PgConnection, profile_id: Option<Uuid>) -> Result<Vec<(Uuid, Uuid, bool)>> {
    Ok(sqlx::query_as(SEDIMENT_ROWS).bind(profile_id).fetch_all(conn).await?)
}

/// Single authoritative range resolution for a stored observation, shared by every writer and
/// `rederive`.
///
/// The fields are private and every constructor derives the stored bounds from the band that
/// judges the value, so the range a result is judged against always carries exactly the numeric
/// bounds that are stored with it.
#[derive(Debug, Clone)]
pub struct ResolvedRange {
    outcome: RangeOutcome,
    check: Option<Check>,
    basis: RefBasis,
    pregnancy: PregnancyEffect,
}

/// What a recorded or unknown pregnancy did to a row's range (issue 432).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PregnancyEffect {
    /// The range would be picked the same whatever the pregnancy.
    #[default]
    None,
    /// Judged on the general band beside a band for pregnancy, with no pregnancy recorded.
    Assumed,
    /// A recorded pregnancy covers the date and the range has a band for pregnancy: nothing judges
    /// the value. Only a judgement that is shown says this, never a stored one (issue 517).
    Unjudged,
}

/// What the resolver decided for a stored row. Each variant fixes both the range that judges the
/// value and the bounds that are stored, so the two can never come from different bands, dates or
/// profiles.
#[derive(Debug, Clone, PartialEq)]
pub enum RangeOutcome {
    /// No band judges the value and no bounds are stored.
    None,
    /// A band of the printed (or typed) range was picked for this profile on the stored date: it
    /// judges the value, and its bounds and applicability are stored.
    Band(RefRange),
    /// The stored numeric bounds are kept and judge the value, read with their printed operator.
    KeptStored(RefRange),
    /// Received bounds that cannot judge the value: a text value, bounds out of order, or a value on
    /// another scale. They are stored exactly as received; `band` judges instead (a text band for a
    /// text value, the printed band for a number on the bounds' own scale), or nothing.
    Received {
        low: Option<Decimal>,
        high: Option<Decimal>,
        applies: Option<Value>,
        band: Option<RefRange>,
    },
    /// Stored bounds of a range that is not this profile's, or that was sent on two scales
    /// ([`RefBasis::unfit`]): they stay stored and judge nothing.
    Unfit {
        low: Option<Decimal>,
        high: Option<Decimal>,
        applies: Option<Value>,
    },
    /// The row stores no numeric bounds and never gains them: the band picked from its printed
    /// range judges it, and only the band's applicability is stored.
    PrintedBand(RefRange),
    /// The row stores no numeric bounds and its band's sex or age is now unknown or matches no
    /// band: its stored applicability stays, and the historical band judges only when it is valid.
    KeptApplies { applies: Value, band: Option<RefRange> },
}

impl RangeOutcome {
    /// The range the value is judged against.
    fn range(&self) -> Option<&RefRange> {
        match self {
            RangeOutcome::None | RangeOutcome::Unfit { .. } => None,
            RangeOutcome::Band(r) | RangeOutcome::KeptStored(r) | RangeOutcome::PrintedBand(r) => Some(r),
            RangeOutcome::Received { band, .. } | RangeOutcome::KeptApplies { band, .. } => band.as_ref(),
        }
    }
}

impl ResolvedRange {
    /// The decision, for callers that report which path was taken.
    pub fn outcome(&self) -> &RangeOutcome {
        &self.outcome
    }

    /// The range the value is judged against.
    pub fn range(&self) -> Option<&RefRange> {
        self.outcome.range()
    }

    /// Numeric lower bound to persist.
    pub fn ref_low(&self) -> Option<Decimal> {
        match &self.outcome {
            RangeOutcome::Band(r) | RangeOutcome::KeptStored(r) => r.low,
            RangeOutcome::Received { low, .. } | RangeOutcome::Unfit { low, .. } => *low,
            RangeOutcome::None | RangeOutcome::PrintedBand(_) | RangeOutcome::KeptApplies { .. } => None,
        }
    }

    /// Numeric upper bound to persist.
    pub fn ref_high(&self) -> Option<Decimal> {
        match &self.outcome {
            RangeOutcome::Band(r) | RangeOutcome::KeptStored(r) => r.high,
            RangeOutcome::Received { high, .. } | RangeOutcome::Unfit { high, .. } => *high,
            RangeOutcome::None | RangeOutcome::PrintedBand(_) | RangeOutcome::KeptApplies { .. } => None,
        }
    }

    /// `ref_applies` metadata to persist.
    pub fn ref_applies(&self) -> Option<Value> {
        match &self.outcome {
            RangeOutcome::None => None,
            RangeOutcome::Band(r) | RangeOutcome::KeptStored(r) | RangeOutcome::PrintedBand(r) => {
                non_empty_applies(&r.applies_to)
            }
            RangeOutcome::Received { applies, .. } | RangeOutcome::Unfit { applies, .. } => applies.clone(),
            RangeOutcome::KeptApplies { applies, .. } => Some(applies.clone()),
        }
    }

    /// The range check (`range` pass, or a failed `range_parse`) when the row has a printed range.
    pub fn check(&self) -> Option<&Check> {
        self.check.as_ref()
    }

    /// The basis the stored range and bounds are read with: the row's, or, when the range was read
    /// again in the unit of a value on another scale, that unit's. Writers store this one.
    pub fn basis(&self) -> &RefBasis {
        &self.basis
    }

    /// Failed checks only: the non-blocking warnings a correction shows, and the passing note of a
    /// judgment that assumed the person is not pregnant (informational, never blocking).
    pub fn warnings(&self) -> Vec<Check> {
        self.check
            .iter()
            .filter(|c| !c.ok || c.reason.as_deref() == Some("assumed_not_pregnant"))
            .cloned()
            .collect()
    }

    /// What a recorded or unknown pregnancy did to this range.
    pub fn pregnancy(&self) -> PregnancyEffect {
        self.pregnancy
    }

    fn finish(outcome: RangeOutcome, check: Option<Check>, mut basis: RefBasis, pregnancy: PregnancyEffect) -> Self {
        basis.assumed_not_pregnant = pregnancy == PregnancyEffect::Assumed;
        basis.unfit = matches!(outcome, RangeOutcome::Unfit { .. });
        ResolvedRange {
            outcome,
            check,
            basis,
            pregnancy,
        }
    }
}

/// True when the row's printed range originated from a hand-entry / agent form rather than a
/// report or structured import. Keyed on provenance (`document_id` and original `source_kind`),
/// never on the latest correction's author. Only rows stored before migration 1803 are read this
/// way; every row since stores its [`RefBasis`].
fn is_manual_range_source(row: &Observation) -> bool {
    row.document_id.is_none() && matches!(row.source_kind.as_str(), "self_reported" | "agent_written")
}

fn non_empty_applies(v: &Value) -> Option<Value> {
    v.as_object().is_some_and(|o| !o.is_empty()).then(|| v.clone())
}

fn needs_unknown_demographic(applies: &Value, ctx: &JudgingContext) -> bool {
    (applies.get("sex").is_some() && ctx.sex().is_none())
        || (AGE_KEYS.iter().any(|k| applies.get(k).is_some()) && ctx.age_at_precision().is_none())
}

/// Whether `applies` names a sex or an age this profile is known not to have, or a pregnancy for a
/// male: a range for someone else. What the profile does not say never rules a range out (#261).
fn for_someone_else(applies: &Value, ctx: &JudgingContext) -> bool {
    if applies.get("pregnancy") == Some(&Value::Bool(true)) && ctx.pregnancy() == Pregnancy::No {
        return true;
    }
    let mut known = applies.as_object().cloned().unwrap_or_default();
    known.shift_remove("pregnancy");
    if ctx.sex().is_none() {
        known.shift_remove("sex");
    }
    if ctx.age_at_precision().is_none() {
        for key in AGE_KEYS {
            known.shift_remove(key);
        }
    }
    let band = RefRange {
        low: None,
        high: None,
        text: String::new(),
        applies_to: Value::Object(known),
        low_inclusive: true,
        high_inclusive: true,
        text_code: None,
    };
    pick_range_at(&[band], ctx.sex(), ctx.age_at_precision()).is_none()
}

/// A band is usable only when its bounds are in order; the same rule rejects a freshly picked
/// band, received bounds and a historical band recovered for a profile whose sex or age is now
/// unknown.
fn inverted(r: &RefRange) -> Option<Check> {
    match (r.low, r.high) {
        (Some(lo), Some(hi)) if lo >= hi => Some(fail(
            "range",
            "range_parse",
            format!("low {} is not below high {}", py_decimal_str(&lo), py_decimal_str(&hi)),
        )),
        _ => None,
    }
}

/// The band of `text` whose bounds are the stored ones, read in the range's own unit, to recover
/// the printed operator (`<` or `<=`).
fn find_matching_band(
    text: &str,
    lang: &str,
    unit: Option<&str>,
    matches_bounds: impl Fn(&RefRange) -> bool,
) -> Result<Option<RefRange>> {
    if text.is_empty() {
        return Ok(None);
    }
    if let Some(range) = parse_range(text, lang, unit)?.into_iter().find(&matches_bounds) {
        return Ok(Some(range));
    }
    if let Some(range) = parse_typed_bounds_text(text, unit).filter(&matches_bounds) {
        return Ok(Some(range));
    }
    for l in tables::LANGS {
        if let Some(range) = parse_range(text, l, unit)?.into_iter().find(&matches_bounds) {
            return Ok(Some(range));
        }
    }
    Ok(None)
}

/// The language the range parser reads a text in when its source names none it reads (no report,
/// or a language without range tables). It is a fact of the parser, not a reader's language.
const RANGE_DEFAULT_LANG: &str = "en";

/// A language the range parser reads, else [`RANGE_DEFAULT_LANG`]: the one rule every range reader
/// (writers, the review-queue judge, rederive) reads a source's language with.
fn known_lang(lang: Option<&str>) -> &'static str {
    lang.and_then(ownhealth_core::langs::of_tag)
        .and_then(|l| tables::LANGS.iter().copied().find(|known| *known == l))
        .unwrap_or(RANGE_DEFAULT_LANG)
}

/// The language a FHIR resource's text is read in: the registry language of its `language` tag
/// when the range parser reads it, else [`RANGE_DEFAULT_LANG`].
pub fn resource_language(resource: &Value) -> &'static str {
    known_lang(
        resource
            .get("language")
            .and_then(Value::as_str)
            .and_then(ownhealth_core::langs::of_tag),
    )
}

/// The basis of a range read now: its bounds come from `source`, it was printed for `unit` (whose
/// [`UnitInput`] tag says whether it is an authoritative UCUM code or display text; unreadable
/// display text is kept verbatim so `same_scale` still matches the row's own display unit, while
/// blank/placeholder strings become `None`), and its text reads in `lang`.
pub fn read_basis(source: BoundsSource, unit: Option<UnitInput<'_>>, lang: &str) -> RefBasis {
    let canonical = unit.and_then(|u| match u {
        UnitInput::Ucum(code) => crate::units::read_unit(Some(code), crate::units::UnitOrigin::UcumCode),
        UnitInput::Display(raw) => crate::units::read_unit(Some(raw), crate::units::UnitOrigin::Display),
    });
    let unit_display_only = canonical.is_some() && unit.and_then(UnitInput::as_ucum).is_none();
    RefBasis {
        source,
        unit: canonical,
        lang: known_lang(Some(lang)).into(),
        inactive: false,
        unfit: false,
        assumed_not_pregnant: false,
        pregnancy_range_sent: false,
        keep_identity: false,
        carried_ucum: None,
        reexpressed: false,
        unit_cleared: false,
        unit_display_only,
        keep_method: false,
        method_derived: false,
    }
}

/// The authoritative UCUM code to carry on [`RefBasis::carried_ucum`] when `source_ucum` resolves
/// to a UCUM unit that differs from reading `display` as display text (or when `display` is
/// unreadable/absent). Returns `None` when `display` alone already resolves to the same unit.
pub fn carried_ucum_for(source_ucum: Option<&str>, display: Option<&str>) -> Option<String> {
    let code = source_ucum
        .map(str::trim)
        .filter(|c| !crate::units::is_absent_unit(Some(c)))?;
    let Some(resolved) = crate::units::read_unit(Some(code), crate::units::UnitOrigin::UcumCode) else {
        // An unreadable received code (for example `103/uL` or `Mil/mcL`) beside a readable display
        // unit (`10³/uL` or `M/uL`) must still be carried across corrections so rederive and later
        // readers do not silently fall back to the display unit.
        return crate::units::read_unit(display, crate::units::UnitOrigin::Display)
            .is_some()
            .then(|| code.to_string());
    };
    if crate::units::read_unit(display, crate::units::UnitOrigin::Display).as_deref() == Some(resolved.as_str()) {
        None
    } else {
        Some(resolved)
    }
}

/// The basis of a row stored before migration 1803, as its writers read it: received bounds when
/// it or a row it corrects came from a structured import, typed when its range was typed on a
/// form, else printed; the range printed for the row's unit, read as every writer reads a stored
/// value's unit (`units::unit_of` of the code its source sent, `source`, and its display unit); the
/// text in the language its received FHIR resource names, else its report's (`doc_lang`).
fn legacy_basis(row: &Observation, received: bool, doc_lang: &str, source: Option<&str>) -> RefBasis {
    let unit_input = UnitInput::from_pair(source, row.printed_unit.as_deref());
    let resolved_unit = unit_input.and_then(UnitInput::resolve);
    let bounds = if received {
        BoundsSource::Received
    } else if is_manual_range_source(row)
        && row
            .printed_ref_range
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .is_none_or(|pr| parse_typed_bounds_text(pr, resolved_unit.as_deref()).is_some())
    {
        BoundsSource::Typed
    } else {
        BoundsSource::Printed
    };
    // every committed row carries a FHIR resource; only a received one that names its language says
    // what the range text is written in
    let resource = row.source_resource();
    let lang = if received && resource.get("language").is_some() {
        resource_language(resource)
    } else {
        doc_lang
    };
    read_basis(bounds, unit_input, lang)
}

/// The value's UCUM code for a stored observation row, read through [`value_ucum`].
pub async fn stored_value_ucum(conn: &mut PgConnection, row: &Observation) -> Result<Option<String>> {
    let (fhir_import, import_ref): (bool, Option<String>) =
        sqlx::query_as("select coalesce(bool_or(kind = 'fhir_import'), false), max(import_ref) from src where id = $1")
            .bind(&row.src_id)
            .fetch_one(&mut *conn)
            .await?;
    Ok(value_ucum(
        ValueSource::stored(fhir_import, row, import_ref.as_deref()),
        ReviewedUnit::Stored,
    ))
}

/// The basis a stored row's range is read with: the one it stores, else [`legacy_basis`]. A
/// correction that keeps the range keeps this basis, so the range is read as it always was.
pub async fn stored_basis(conn: &mut PgConnection, row: &Observation) -> Result<RefBasis> {
    if let Some(basis) = row.basis() {
        return Ok(basis.clone());
    }
    let received = has_fhir_bounds(&mut *conn, row.id).await?;
    let doc_lang = range_language(&mut *conn, row.document_id).await?;
    let source = stored_value_ucum(&mut *conn, row).await?;
    Ok(legacy_basis(row, received, doc_lang, source.as_deref()))
}

/// The columns of a row, as it will be stored, that decide its reference range: the range truth it
/// carries (printed range, stored bounds and applicability), the [`RefBasis`] they are read with,
/// and the value it stores with the unit that value is on.
///
/// The fields are private and every constructor takes the value and basis that will be stored, and
/// the value's unit as its source gave it (a UCUM code and a display unit), which it reads through
/// [`crate::units::unit_of`]; so every writer and rederive judge a row on the same inputs, and the
/// rules live once in [`resolve_stored_range`].
#[derive(Debug, Clone)]
pub struct RangeInput<'a> {
    printed_ref_range: Option<&'a str>,
    ref_low: Option<Decimal>,
    ref_high: Option<Decimal>,
    ref_applies: Option<&'a Value>,
    basis: &'a RefBasis,
    numeric_value: bool,
    /// the value's unit (`units::unit_of`)
    unit: Option<String>,
    /// A new row with no decision stored yet: its bounds are those of the band picked now.
    fresh: bool,
}

impl<'a> RangeInput<'a> {
    /// A stored row stored again as it is (`rederive`): its own value, unit, bounds and basis.
    /// `source_ucum` is the UCUM code its value is read with ([`value_ucum`]).
    pub fn stored(row: &'a Observation, basis: &'a RefBasis, source_ucum: Option<&str>) -> Self {
        Self {
            printed_ref_range: row.printed_ref_range.as_deref(),
            ref_low: row.ref_low,
            ref_high: row.ref_high,
            ref_applies: row.ref_applies.as_ref(),
            basis,
            numeric_value: row.value_num.is_some(),
            unit: crate::units::unit_of(source_ucum, row.printed_unit.as_deref()),
            fresh: false,
        }
    }

    /// The row that replaces `previous` and keeps its range: its printed range, bounds and basis
    /// ([`stored_basis`]), with `value_num` stored in the display unit `unit`.
    pub fn replacing(
        previous: &'a Observation,
        basis: &'a RefBasis,
        value_num: Option<Decimal>,
        unit: Option<&str>,
    ) -> Self {
        Self::replacing_with_ucum(previous, basis, value_num, None, unit)
    }

    /// Like [`RangeInput::replacing`], keeping `source_ucum` (from [`value_ucum`]) when the
    /// measurement's unit was not edited.
    pub fn replacing_with_ucum(
        previous: &'a Observation,
        basis: &'a RefBasis,
        value_num: Option<Decimal>,
        source_ucum: Option<&str>,
        unit: Option<&str>,
    ) -> Self {
        Self {
            numeric_value: value_num.is_some(),
            unit: crate::units::unit_of(source_ucum, unit),
            ..Self::stored(previous, basis, source_ucum)
        }
    }

    /// A row about to be committed as it stands (a review-queue or proposal accept, edits
    /// included): its range, bounds, value and unit, read with `basis`. `source_ucum` is the UCUM
    /// code its source (or its reviewer) gave with the value.
    pub fn committing(obs: &'a ObservationIn, basis: &'a RefBasis, source_ucum: Option<&str>) -> Self {
        Self {
            printed_ref_range: obs.printed_ref_range.as_deref(),
            ref_low: obs.ref_low,
            ref_high: obs.ref_high,
            ref_applies: obs.ref_applies.as_ref(),
            basis,
            numeric_value: obs.value_num.is_some(),
            unit: crate::units::unit_of(source_ucum, obs.printed_unit.as_deref()),
            fresh: false,
        }
    }

    /// A new row whose range is read now with `basis` (printed on a report, typed on a form, or
    /// edited by a reviewer): the band picked now judges it, and a number stores that band's bounds.
    pub fn fresh(
        printed_ref_range: Option<&'a str>,
        value_num: Option<Decimal>,
        source_ucum: Option<&str>,
        unit: Option<&str>,
        basis: &'a RefBasis,
    ) -> Self {
        Self {
            printed_ref_range,
            ref_low: None,
            ref_high: None,
            ref_applies: None,
            basis,
            numeric_value: value_num.is_some(),
            unit: crate::units::unit_of(source_ucum, unit),
            fresh: true,
        }
    }

    /// A new row with the bounds its source sent (FHIR), or none: they are stored as received.
    #[allow(clippy::too_many_arguments)]
    pub fn received(
        printed_ref_range: Option<&'a str>,
        ref_low: Option<Decimal>,
        ref_high: Option<Decimal>,
        ref_applies: Option<&'a Value>,
        value_num: Option<Decimal>,
        source_ucum: Option<&str>,
        unit: Option<&str>,
        basis: &'a RefBasis,
    ) -> Self {
        Self {
            printed_ref_range,
            ref_low,
            ref_high,
            ref_applies,
            basis,
            numeric_value: value_num.is_some(),
            unit: crate::units::unit_of(source_ucum, unit),
            fresh: false,
        }
    }
}

/// Where a row's value came from, as [`value_ucum`] reads its unit: the resource its FHIR source
/// sent (none for a row any other source wrote), the part of it the row's value came from, as its
/// importer named it in the row's `import_ref`, and the row's LOINC.
#[derive(Debug, Clone, Copy)]
pub struct ValueSource<'a> {
    resource: Option<&'a Value>,
    part: ValuePart,
    loinc: Option<&'a str>,
    carried_ucum: Option<&'a str>,
    unit_cleared: bool,
}

impl<'a> ValueSource<'a> {
    /// A row from a source of kind `fhir_import` or another, which sent `resource` (the resource as
    /// sent: `source_fhir`, else `fhir`) and named the part with `import_ref` (`src.import_ref`).
    pub fn new(
        fhir_import: bool,
        resource: Option<&'a Value>,
        import_ref: Option<&str>,
        loinc: Option<&'a str>,
    ) -> Self {
        Self {
            resource: resource.filter(|_| fhir_import),
            part: ValuePart::of_import_ref(import_ref),
            loinc,
            carried_ucum: None,
            unit_cleared: false,
        }
    }

    /// Attach the authoritative UCUM code carried on [`RefBasis::carried_ucum`] (and whether the
    /// reviewer explicitly cleared the unit via [`RefBasis::unit_cleared`]), used when a row's
    /// provenance is no longer `fhir_import` or its unit was cleared on a FHIR row.
    pub fn with_carried_ucum(mut self, basis: Option<&'a RefBasis>) -> Self {
        self.carried_ucum = basis.and_then(|b| b.carried_ucum.as_deref());
        self.unit_cleared = basis.is_some_and(|b| b.unit_cleared);
        self
    }

    /// A stored row, from a source of kind `fhir_import` or another, whose `src.import_ref` is
    /// `import_ref`.
    pub fn stored(fhir_import: bool, row: &'a Observation, import_ref: Option<&str>) -> Self {
        Self::new(
            fhir_import,
            Some(row.source_resource()),
            import_ref,
            row.loinc.as_deref(),
        )
        .with_carried_ucum(row.basis())
    }

    /// A row about to be committed by lane A's judge: `received` is the part a FHIR source's
    /// resource gave its value ([`ownhealth_core::observations::Judge`]).
    fn committing(obs: &'a ObservationIn, received: Option<ValuePart>) -> Self {
        Self {
            resource: received.and(obs.fhir.as_ref().map(Received::sent)),
            part: received.unwrap_or_default(),
            loinc: obs.loinc.as_deref(),
            carried_ucum: obs.ref_basis.as_ref().and_then(|b| b.carried_ucum.as_deref()),
            unit_cleared: obs.ref_basis.as_ref().is_some_and(|b| b.unit_cleared),
        }
    }
}

/// What a reviewer left of a row's unit, as [`explicit_ucum`] / [`value_ucum`] reads it.
#[derive(Debug, Clone, Copy)]
pub enum ReviewedUnit<'a> {
    /// A row about to be committed, with the inputs its reviewer changed: a corrected unit is the
    /// code they gave (none for a display unit alone).
    Edit(&'a Edited),
    /// A stored row: its explicit UCUM code comes only from `basis.carried_ucum` or the received
    /// FHIR `valueQuantity.code`, never inferred from derived `unit_ucum`.
    Stored,
}

/// The single source of truth for an observation's explicit UCUM code: returns ONLY a
/// reviewer-entered code (`edited.ucum` when `edited.unit`), `basis.carried_ucum`, or the received
/// FHIR `valueQuantity.code` on the row's own part of the resource (unless `basis.unit_cleared`
/// marks an explicit unit removal). A placeholder a source sent as its code (`-`, `--`, `.`) is no
/// code (issue 431). Never reads or infers from derived `unit_ucum`.
pub fn explicit_ucum(source: ValueSource<'_>, reviewed: ReviewedUnit<'_>) -> Option<String> {
    if let ReviewedUnit::Edit(edited) = reviewed
        && edited.unit
    {
        return edited.ucum.clone();
    }
    if source.unit_cleared {
        return None;
    }
    source
        .carried_ucum
        .map(str::to_string)
        .or_else(|| {
            source
                .resource
                .and_then(|res| sent_ucum(res, source.part, source.loinc))
                .map(|code| crate::units::received_code(&code))
        })
        .filter(|code| !crate::units::is_absent_unit(Some(code)))
}

/// The UCUM code a row's value is read with, delegating to [`explicit_ucum`].
///
/// The one reader of a row's value unit: the judge, rederive, the stored basis, the trend view and
/// the rules engine all read it here, so they never disagree on a row (a scan in
/// `ownhealth-api/tests/value_unit_readers.rs` refuses any other reader).
pub fn value_ucum(source: ValueSource<'_>, reviewed: ReviewedUnit<'_>) -> Option<String> {
    explicit_ucum(source, reviewed)
}

/// Resolve the judging range and persisted bounds for a row.
///
/// `row` is the row as it will be stored (see [`RangeInput`]); `ctx` is derived from the timing the
/// row will be stored with. Every writer (hand entry, structured writer, MCP correction, imports,
/// review-queue accepts) and `rederive` call this function, so a stored row is always the row
/// rederive would store. The rules:
///
/// - **language and unit**: the printed range is read in its basis language and in the unit it
///   was printed for, never in the unit of the value stored now.
/// - **scale**: a range judges only a number on its own scale ([`crate::units::same_scale`]). For a
///   number in another unit the printed text is read again in that unit when it reads differently
///   there (`2.234` is 2234 per µL in a Spanish report, 2.234 with no unit), and that unit becomes
///   the basis; otherwise the number is unassessed: printed and typed bounds are dropped, received
///   bounds stay stored and judge nothing. A cutoff from another scale is never kept, and
///   restoring the unit reads the range again.
/// - **value kind**: numeric bounds judge a number only. A text value keeps received bounds as
///   received and carries no printed or typed bounds.
/// - **source**: received bounds are never re-picked; bounds out of order never judge, and the
///   printed band judges instead.
pub fn resolve_stored_range(row: &RangeInput<'_>, ctx: &JudgingContext) -> Result<ResolvedRange> {
    let basis = row.basis;
    if basis.inactive {
        let outcome = if basis.source == BoundsSource::Received {
            RangeOutcome::Received {
                low: row.ref_low,
                high: row.ref_high,
                applies: row.ref_applies.and_then(non_empty_applies),
                band: None,
            }
        } else {
            RangeOutcome::None
        };
        return Ok(ResolvedRange::finish(
            outcome,
            None,
            basis.clone(),
            PregnancyEffect::None,
        ));
    }
    let stored_bounds = row.ref_low.is_some() || row.ref_high.is_some();
    // whom received bounds were sent for is read from the resource, before this
    // ([`sent_pregnancy_repick`]); a printed range says it itself, below
    if basis.unfit && basis.source == BoundsSource::Received && stored_bounds {
        return Ok(ResolvedRange::finish(
            RangeOutcome::Unfit {
                low: row.ref_low,
                high: row.ref_high,
                applies: row.ref_applies.and_then(non_empty_applies),
            },
            None,
            basis.clone(),
            PregnancyEffect::None,
        ));
    }
    if row.numeric_value
        && !crate::units::same_scale(basis.unit.as_deref(), row.unit.as_deref())
        && !(basis.source == BoundsSource::Received && stored_bounds)
        && let Some((moved, picked)) = reread_basis(row, ctx)?
    {
        // The band that applies to the row reads differently in the value's unit (`2.234` is 2234
        // per µL in a Spanish report): the range is read again in that unit, which becomes the unit
        // of its basis. Stored bounds stay only when they are the band this reading picks for the
        // row; any other stored bounds are of the old scale, or of a reading that picks no band
        // (two bands that disagree), and are replaced by the band picked now, if any.
        let on_new_scale = picked
            .as_ref()
            .is_some_and(|b| (b.low, b.high) == (row.ref_low, row.ref_high));
        let replace = stored_bounds && !on_new_scale;
        let again = RangeInput {
            basis: &moved,
            ref_low: if replace { None } else { row.ref_low },
            ref_high: if replace { None } else { row.ref_high },
            ref_applies: if replace { None } else { row.ref_applies },
            fresh: replace,
            ..row.clone()
        };
        let (outcome, check, pregnancy) = decide_with(&again, ctx)?;
        return Ok(ResolvedRange::finish(outcome, check, moved, pregnancy));
    }
    let (outcome, check, pregnancy) = decide_with(row, ctx)?;
    Ok(ResolvedRange::finish(outcome, check, basis.clone(), pregnancy))
}

/// The basis to read `row`'s printed range in the unit of the value it stores, with the band that
/// reading picks for the row's sex and age (none when two applicable bands disagree), when a band
/// that applies to the row reads differently there than in the range's own unit. None when every
/// applicable band reads the same (`70 - 100` is the same cutoff whatever the unit, so it never
/// judges a value on another scale), or when no band applies. A band that does not apply never
/// moves the basis. A typed range reads the same in every unit.
fn reread_basis(row: &RangeInput<'_>, ctx: &JudgingContext) -> Result<Option<(RefBasis, Option<RefRange>)>> {
    let Some(pr) = row.printed_ref_range.filter(|s| !s.trim().is_empty()) else {
        return Ok(None);
    };
    if row.basis.source == BoundsSource::Typed && parse_typed_bounds_text(pr, row.basis.unit.as_deref()).is_some() {
        return Ok(None);
    }
    let lang = row.basis.lang.as_str();
    let own = parse_range(pr, lang, row.basis.unit.as_deref())?;
    let again = parse_range(pr, lang, row.unit.as_deref())?;
    // one text read twice: the same bands, with the same applicability, in the same order
    if own.len() != again.len() || own.iter().zip(&again).any(|(a, b)| a.applies_to != b.applies_to) {
        return Ok(None);
    }
    // Compare the winning band on both readings before moving the basis: changes to lower-ranked
    // bands do not move the basis when the winning cutoff itself stays unchanged.
    let own_pick = pick_range_at(&own, ctx.sex(), ctx.age_at_precision());
    let again_pick = pick_range_at(&again, ctx.sex(), ctx.age_at_precision());
    let same_winner = match (own_pick, again_pick) {
        (Some(a), Some(b)) => (a.low, a.high) == (b.low, b.high) && a.applies_to == b.applies_to,
        (None, None) => true,
        _ => false,
    };
    if same_winner {
        return Ok(None);
    }
    let mut moved = read_basis(row.basis.source, UnitInput::from_stored(row.unit.as_deref()), lang);
    moved.keep_identity = row.basis.keep_identity;
    moved.keep_method = row.basis.keep_method;
    moved.method_derived = row.basis.method_derived;
    moved.carried_ucum.clone_from(&row.basis.carried_ucum);
    moved.reexpressed = row.basis.reexpressed;
    moved.unit_cleared = row.basis.unit_cleared;
    moved.pregnancy_range_sent = row.basis.pregnancy_range_sent;
    Ok(Some((moved, again_pick.cloned())))
}

#[cfg(test)]
fn decide(row: &RangeInput<'_>, ctx: &JudgingContext) -> Result<(RangeOutcome, Option<Check>)> {
    decide_with(row, ctx).map(|(outcome, check, _)| (outcome, check))
}

/// The failed range check of a result left unjudged by a recorded pregnancy (issue 432).
pub fn pregnancy_unjudged_check() -> Check {
    fail(
        "range",
        "range_parse",
        "the report's range depends on pregnancy and a recorded pregnancy covers this date, but its \
         trimester is not known: no range is picked"
            .into(),
    )
}

/// Whether `band` is of the kind that judges the value ([`crate::text::interpret`]): bounds a
/// number, a coded, titre or text band a text.
fn can_judge(band: &RefRange, numeric_value: bool) -> bool {
    let bounds = band.low.is_some() || band.high.is_some();
    band.text_code.is_some()
        || bounds == numeric_value
        || (!numeric_value && crate::text::range_titre(&band.text).is_some())
}

fn decide_with(row: &RangeInput<'_>, ctx: &JudgingContext) -> Result<(RangeOutcome, Option<Check>, PregnancyEffect)> {
    let (outcome, mut check, unjudged) = decide_outcome(row, ctx)?;
    let noted = check
        .as_ref()
        .is_some_and(|c| c.reason.as_deref() == Some("assumed_not_pregnant"));
    // a range that cannot judge the value (it is on another scale, or a number's range beside a
    // text) assumes nothing about it
    let judged = outcome.range().is_some_and(|band| can_judge(band, row.numeric_value));
    if noted && !judged {
        check = Some(Check::pass("range"));
    }
    let pregnancy = if unjudged {
        PregnancyEffect::Unjudged
    } else if judged
        && (noted
            || (row.basis.pregnancy_range_sent_beside()
                && row.basis.source == BoundsSource::Received
                && ctx.pregnancy() == Pregnancy::Unknown))
    {
        // a printed range read again, or a received range the source sent beside one for pregnancy
        PregnancyEffect::Assumed
    } else {
        PregnancyEffect::None
    };
    Ok((outcome, check, pregnancy))
}

fn decide_outcome(row: &RangeInput<'_>, ctx: &JudgingContext) -> Result<(RangeOutcome, Option<Check>, bool)> {
    let basis = row.basis;
    let lang = basis.lang.as_str();
    let range_unit = basis.unit.as_deref();
    let printed = row.printed_ref_range.filter(|s| !s.trim().is_empty());
    let mut check: Option<Check> = None;
    let mut picked: Option<RefRange> = None;
    let mut operator_hint: Option<RefRange> = None;
    let mut bands: Vec<RefRange> = Vec::new();
    let mut unjudged = false;

    if let Some(pr) = printed {
        if basis.source == BoundsSource::Typed {
            let candidates = parse_typed_bounds_candidates(pr, range_unit);
            let has_stored = row.ref_low.is_some() || row.ref_high.is_some();
            let typed = if has_stored {
                candidates
                    .iter()
                    .find(|c| (c.low, c.high) == (row.ref_low, row.ref_high))
                    .cloned()
            } else {
                candidates.first().cloned()
            };
            if let Some(m) = typed {
                check = Some(inverted(&m).unwrap_or_else(|| Check::pass("range")));
                picked = inverted(&m).is_none().then(|| m.clone());
                bands = vec![m];
            } else if has_stored && !candidates.is_empty() {
                check = Some(fail(
                    "range",
                    "range_bounds_mismatch",
                    format!("stored bounds do not match {}", py_repr(pr)),
                ));
                operator_hint = candidates
                    .into_iter()
                    .find(|c| c.low.is_some() == row.ref_low.is_some() && c.high.is_some() == row.ref_high.is_some())
                    .filter(|c| inverted(c).is_none());
            } else {
                check = Some(fail(
                    "range",
                    "range_parse",
                    format!("cannot read the range {}", py_repr(pr)),
                ));
            }
        } else {
            bands = parse_range(pr, lang, range_unit)?;
            if bands.is_empty() {
                check = Some(fail(
                    "range",
                    "range_parse",
                    format!("cannot read the range {}", py_repr(pr)),
                ));
            } else if ctx.pregnancy_bands_unjudged(&bands) {
                unjudged = true;
                check = Some(pregnancy_unjudged_check());
            } else if let Some(r) = pick_range_at(&bands, ctx.sex(), ctx.age_at_precision()).cloned() {
                check = Some(inverted(&r).unwrap_or_else(|| {
                    if ctx.assumes_not_pregnant(&bands) {
                        assumed_not_pregnant_check()
                    } else {
                        Check::pass("range")
                    }
                }));
                picked = inverted(&r).is_none().then_some(r);
            } else {
                check = Some(fail(
                    "range",
                    "range_parse",
                    "no printed range applies to this profile's sex and age".into(),
                ));
            }
        }
    }

    let row_applies = row.ref_applies.and_then(non_empty_applies);
    let numeric_value = row.numeric_value;
    let received = basis.source == BoundsSource::Received;
    let stored_bounds = row.ref_low.is_some() || row.ref_high.is_some();

    // received bounds the source sent beside a range for pregnancy: a pregnancy recorded on the
    // row's date leaves them unjudged, on every re-derivation (the bit is the resource's, never the
    // last judgement's)
    if received && basis.pregnancy_range_sent_beside() && ctx.pregnant() && !unjudged {
        unjudged = true;
        check = Some(pregnancy_unjudged_check());
    }
    if unjudged {
        // no stored, received or historical range may judge it (a fresh import of the same result
        // stays unassessed); received bounds stay as evidence
        let outcome = if received && stored_bounds {
            RangeOutcome::Received {
                low: row.ref_low,
                high: row.ref_high,
                applies: row_applies,
                band: None,
            }
        } else {
            RangeOutcome::None
        };
        return Ok((outcome, check, true));
    }

    if numeric_value && !crate::units::same_scale(range_unit, row.unit.as_deref()) {
        // a number on another scale, and the range text reads the same in its unit: no cutoff of
        // this range judges it
        let outcome = if received {
            RangeOutcome::Received {
                low: row.ref_low,
                high: row.ref_high,
                applies: row_applies,
                band: None,
            }
        } else {
            RangeOutcome::None
        };
        return Ok((outcome, check, false));
    }

    if row.fresh {
        // a new row: the band picked now judges it, and a number stores its bounds
        let outcome = match picked {
            Some(band) if numeric_value => RangeOutcome::Band(band),
            Some(band) => RangeOutcome::PrintedBand(band),
            None => RangeOutcome::None,
        };
        return Ok((outcome, check, false));
    }

    if stored_bounds && received {
        let kept = received_range(row);
        if numeric_value && inverted(&kept).is_none() {
            return Ok((RangeOutcome::KeptStored(kept), check, false));
        }
        // stored as received; the printed band judges a number, only a text band a text value
        let band = picked.filter(|b| numeric_value || (b.low.is_none() && b.high.is_none()));
        let check = if numeric_value {
            inverted(&kept).or(check)
        } else {
            check
        };
        return Ok((
            RangeOutcome::Received {
                low: row.ref_low,
                high: row.ref_high,
                applies: row_applies,
                band,
            },
            check,
            false,
        ));
    }

    if stored_bounds && numeric_value {
        // Printed or typed bounds of a number. Re-pick only when the stored bounds are a band of
        // the printed range (with the applicability stored) and the band picked now is numeric;
        // otherwise the stored numbers judge, so a missing sex or birth date or a text-only band
        // never drops an H/L flag (#261).
        if let Some(new_band) = &picked {
            let band_derived = match &row_applies {
                Some(applies) => {
                    !needs_unknown_demographic(applies, ctx)
                        && bands
                            .iter()
                            .any(|r| (r.low, r.high) == (row.ref_low, row.ref_high) && r.applies_to == *applies)
                }
                None => {
                    bands.len() >= 2
                        && bands.iter().any(|r| {
                            (r.low, r.high) == (row.ref_low, row.ref_high) && non_empty_applies(&r.applies_to).is_none()
                        })
                }
            };
            if band_derived && (new_band.low.is_some() || new_band.high.is_some()) {
                return Ok((RangeOutcome::Band(new_band.clone()), check, false));
            }
        }
        // every band is for another sex or age, the stored numbers among them: they stay as evidence
        // (issue 532). A band that does apply but cannot judge the number (text only, or its ends out of
        // order) still leaves the stored numbers judging
        if bands.iter().any(|r| (r.low, r.high) == (row.ref_low, row.ref_high))
            && bands.iter().all(|r| for_someone_else(&r.applies_to, ctx))
        {
            return Ok((
                RangeOutcome::Unfit {
                    low: row.ref_low,
                    high: row.ref_high,
                    applies: row_applies,
                },
                check,
                false,
            ));
        }
        let r = stored_numeric_range(row, picked.or(operator_hint))?;
        return Ok((RangeOutcome::KeptStored(r), check, false));
    }

    // no numeric bounds to keep: none stored, or printed or typed bounds of a text value
    if let Some(applies) = &row_applies
        && (picked.is_none() || needs_unknown_demographic(applies, ctx))
    {
        // A conflicting tie between equally specific bands must not fall back to judging with the
        // historical band; keep the stored applicability with no judging band.
        let conflicting_tie = !bands.is_empty()
            && picked.is_none()
            && crate::text::has_conflicting_tie(&bands, ctx.sex(), ctx.age_at_precision());
        let band = if conflicting_tie {
            None
        } else {
            bands
                .iter()
                .find(|r| r.applies_to == *applies && inverted(r).is_none())
                .cloned()
        };
        return Ok((
            RangeOutcome::KeptApplies {
                applies: applies.clone(),
                band,
            },
            check,
            false,
        ));
    }

    // a row that stores no numeric bounds never gains them: the band judges it. A range sent as text
    // only for people who are not pregnant keeps saying so, which its text does not (issue 432)
    let not_pregnant = row_applies.filter(|a| received && a.get("pregnancy") == Some(&Value::Bool(false)));
    let outcome = picked.map_or(RangeOutcome::None, |mut band| {
        if let Some(applies) = not_pregnant {
            band.applies_to = applies;
        }
        RangeOutcome::PrintedBand(band)
    });
    Ok((outcome, check, false))
}

/// Received bounds as they judge: both endpoints inclusive, as FHIR defines them (a synthesized
/// `< 5` never makes a received upper bound of 5 strict), with the applicability stored.
fn received_range(row: &RangeInput<'_>) -> RefRange {
    RefRange {
        low: row.ref_low,
        high: row.ref_high,
        text: row.printed_ref_range.unwrap_or_default().into(),
        applies_to: row
            .ref_applies
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new())),
        low_inclusive: true,
        high_inclusive: true,
        text_code: None,
    }
}

fn stored_numeric_range(row: &RangeInput<'_>, parsed: Option<RefRange>) -> Result<RefRange> {
    let applies_to = row
        .ref_applies
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let matches_bounds = |r: &RefRange| (r.low, r.high) == (row.ref_low, row.ref_high) && r.applies_to == applies_to;
    if let Some(range) = parsed.as_ref().filter(|range| matches_bounds(range)) {
        return Ok(range.clone());
    }

    // The bounds already stored for this row identify its printed range: recover its operator.
    let text = row.printed_ref_range.unwrap_or_default();
    if let Some(range) = find_matching_band(text, &row.basis.lang, row.basis.unit.as_deref(), matches_bounds)? {
        return Ok(range);
    }
    let (low_inclusive, high_inclusive) = parsed
        .filter(|r| {
            r.applies_to == applies_to
                && r.low.is_some() == row.ref_low.is_some()
                && r.high.is_some() == row.ref_high.is_some()
        })
        .map_or((true, true), |r| (r.low_inclusive, r.high_inclusive));
    Ok(RefRange {
        low: row.ref_low,
        high: row.ref_high,
        text: text.into(),
        applies_to,
        low_inclusive,
        high_inclusive,
        text_code: None,
    })
}

/// The flag stored for a lab row: the one its range gives, else, for a row whose bounds its source
/// sent or whose bounds are someone else's, the flag the source sent (kept as the printed flag).
/// Every writer and rederive store this, so a received `H` without a range is kept and a range
/// always wins.
fn stored_flag(derived: Option<String>, basis: &RefBasis, printed_flag: Option<&str>) -> Option<String> {
    derived.or_else(|| {
        (basis.source == BoundsSource::Received || basis.unfit)
            .then(|| crate::text::printed_flag_code(printed_flag).map(String::from))
            .flatten()
    })
}

/// Lane A's judge for rows core commits as they stand (a review-queue accept, an amended report,
/// an agent's proposal): the range, bounds, flag and basis rederive gives `obs` stored with `timing`.
/// The columns of a lab row the derived layer is computed from.
struct LayerIn<'a> {
    printed_name: &'a str,
    /// A person has just given the row this name.
    renamed: bool,
    /// A person has just given the row a code or a group: whether it holds is decided by the name alone.
    code_given: bool,
    unit: Option<UnitInput<'a>>,
    value_num: Option<Decimal>,
    value_cmp: Option<&'a str>,
    value_code: Option<&'a str>,
    printed_value: &'a str,
    printed_flag: Option<&'a str>,
    specimen: Option<&'a str>,
    method: Option<&'a str>,
    /// True when the reviewer explicitly supplied `method` in `ObservationEdit`, so `derived_layer`
    /// keeps it rather than stripping it via `source_method` when it matches a unit note.
    method_edited: bool,
    /// The stored method was not the source's (`RefBasis::method_derived`): derive it again.
    method_derived: bool,
    loinc: Option<&'a str>,
    /// the row's LOINC is received truth: committed by an import, or sent by a FHIR source
    received: bool,
    /// the language of the row's report, which names are resolved in
    lang: &'a str,
    provider: Option<&'a str>,
    household_id: Uuid,
    /// the row's profile: the aliases saved for it apply too
    profile_id: Uuid,
}

/// The derived layer (LOINC, alias group, UCUM unit, canonical value, method and the stored flag)
/// that `rederive` stores for a row judged by `resolved`. The review-queue judge stores it too, so
/// an accepted edit of the value, unit or name stores what rederive would. None when the row would
/// lose the LOINC it has: rederive then leaves the row alone.
/// The derived layer of a stored row, whether its value fails the plausibility check, and whether
/// its method came from an alias, a name word or a unit note rather than the source; None
/// when the row keeps a code the derivation would lose.
async fn derived_layer(
    conn: &mut PgConnection,
    x: &LayerIn<'_>,
    resolved: &ResolvedRange,
) -> Result<Option<(Derived, bool, bool)>> {
    // A supplied code outside the cut is still evidence. Never replace it by guessing from the name
    // when an unrelated alias triggers re-derivation.
    let keep_code = x
        .loinc
        .filter(|l| x.received || !tables::loinc_codes().contains_key(*l));
    let (printed_unit, unit_ucum) = match x.unit {
        Some(UnitInput::Ucum(code)) => (None, Some(code)),
        Some(UnitInput::Display(text)) => (Some(text), None),
        None => (None, None),
    };
    // A method the unit note implied (`mg/dL (calc)`) is not the source's: passed back as one it
    // would beat an alias saved since. The note is read again, last, as on import, unless the
    // reviewer explicitly edited `method`.
    let method = if x.method_edited {
        x.method.filter(|m| matches!(*m, "direct" | "calculated"))
    } else if x.method_derived {
        // an alias, a name word or a unit note gave it: those decide again, as on a fresh import
        None
    } else {
        crate::units::source_method(
            x.method.filter(|m| matches!(*m, "direct" | "calculated")),
            printed_unit.or(unit_ucum),
            x.received,
        )
    };
    let mut input = DeriveIn {
        printed_name: x.printed_name,
        printed_unit,
        unit_ucum,
        value: x.value_num,
        comparator: x.value_cmp,
        text_code: x.value_code,
        printed_value: Some(x.printed_value),
        range: resolved.range(),
        printed_flag: x.printed_flag,
        lang: x.lang,
        specimen: x.specimen,
        method,
        provider: x.provider,
        loinc: keep_code,
        household_id: Some(x.household_id),
        profile_id: Some(x.profile_id),
    };
    let (mut derived, _res, mut checks) = derive(Some(&mut *conn), &input).await?;
    if keep_code.is_none()
        && !x.code_given
        && resolve::leaves_specimen(
            x.specimen,
            x.loinc,
            derived.loinc.as_deref(),
            x.renamed.then_some(x.printed_name),
        )
    {
        // no code of another specimen: the row keeps the one it has, and the rest is derived for that one
        if x.loinc.is_none() {
            return Ok(None);
        }
        input.loinc = x.loinc;
        (derived, _, checks) = derive(Some(&mut *conn), &input).await?;
    }
    if derived.loinc.is_none() && x.loinc.is_some() {
        return Ok(None);
    }
    if x.received
        && derived.unit_ucum.is_none()
        && let Some(UnitInput::Ucum(code)) = x.unit
    {
        derived.unit_ucum = Some(code.to_string());
    }
    derived.interpretation = stored_flag(derived.interpretation.take(), resolved.basis(), x.printed_flag);
    let implausible = checks.iter().any(|c| c.name == "plausibility" && !c.ok);
    let method_derived = method_was_derived(derived.method.as_deref(), method, keep_code);
    Ok(Some((derived, implausible, method_derived)))
}

/// Whether `method`, the method a derivation stored, came from an alias, a method word in the name
/// or a note in the unit (issue 397): not the source's (`source`), and not the method of the LOINC
/// the source or a person gave (`loinc`), which is as explicit as a printed method.
fn method_was_derived(method: Option<&str>, source: Option<&str>, loinc: Option<&str>) -> bool {
    let Some(m) = method else {
        return false;
    };
    let code_method = loinc
        .filter(|l| !l.is_empty())
        .and_then(|l| tables::loinc_codes().get(l))
        .map(|c| c.method.as_str())
        .filter(|cm| !cm.is_empty());
    source != Some(m) && code_method != Some(m)
}

/// The reader of the `referenceRange`s of an Observation or one of its components, as the FHIR
/// importer reads them (lane C installs it, [`register_sent_ranges`]).
pub type SentRanges = fn(&Value) -> Vec<crate::SentRange>;

static SENT_RANGES: std::sync::RwLock<Option<SentRanges>> = std::sync::RwLock::new(None);

/// Install the FHIR importer's reader of sent ranges, so a review accept reads a queued row's
/// ranges as its import did.
pub fn register_sent_ranges(reader: SentRanges) {
    if let Ok(mut r) = SENT_RANGES.write() {
        *r = Some(reader);
    }
}

/// The ranges `resource` sent with the part a row's value came from ([`ValuePart`]); none when the
/// part cannot be told.
fn sent_ranges(resource: &Value, part: ValuePart, loinc: Option<&str>) -> Result<Vec<crate::SentRange>> {
    let reader = SENT_RANGES.read().ok().and_then(|r| *r).ok_or(Error::NotImplemented(
        "reading a FHIR row's sent ranges: the FHIR importer is not registered",
    ))?;
    Ok(ownhealth_core::fhir::value_part(resource, part, loinc)
        .map(|p| reader(&Value::Object(p.clone())))
        .unwrap_or_default())
}

/// The basis a received range [`crate::pick_sent_range_in`] picked is stored with: received bounds
/// are on the scale of the unit sent with them, else on the original FHIR value's unit
/// (`value_unit`: never a reviewer's edited unit), and on none when marked unitless. When the
/// endpoints conflicted in scale and the retained text names no unit, the basis is inactive rather
/// than read in the value's unit. What a reviewer pinned on the row (`prev`) stays.
fn sent_pick_basis(
    picked: &crate::SentRange,
    value_unit: Option<&str>,
    lang: &str,
    prev: Option<&RefBasis>,
) -> RefBasis {
    let bounds = picked.low.is_some() || picked.high.is_some();
    let mut basis = if picked.scale_conflict && picked.unit.is_none() {
        read_basis(BoundsSource::Received, UnitInput::from_stored(value_unit), lang)
    } else {
        let unit = if picked.unitless_bounds {
            None
        } else {
            picked
                .unit
                .clone()
                .filter(|_| bounds || picked.scale_conflict)
                .or_else(|| value_unit.map(String::from))
        };
        read_basis(BoundsSource::Received, UnitInput::from_stored(unit.as_deref()), lang)
    };
    if picked.inactive || (picked.scale_conflict && picked.unit.is_none()) {
        basis.inactive = true;
    }
    if let Some(prev) = prev {
        basis.keep_identity = prev.keep_identity;
        basis.keep_method = prev.keep_method;
        basis.method_derived = prev.method_derived;
        basis.carried_ucum.clone_from(&prev.carried_ucum);
        basis.reexpressed = prev.reexpressed;
    }
    basis
}

/// A stored FHIR row whose untouched received range came from a resource that also sent a range
/// for pregnancy, with its range picked again as a fresh import of that resource picks it on the
/// row's date (issue 432), as if no pregnancy were recorded (issue 517). A row stored before the
/// importer read pregnancy ranges learns that the resource sent one (`pregnancy_range_sent`), which
/// a reader's copy is judged by ([`show_judgements`]). When nothing is picked, the stored row is
/// returned unchanged but for that bit: its bounds stay as evidence. None when the
/// resource sent no range for pregnancy, the row's part cannot be told, or the importer's reader is
/// not installed. A range or bounds a reviewer gave are never received ones, so never picked again.
/// The same holds for a range sent for a sex or an age, with or without one for pregnancy (issue
/// 518), and there a corrected profile that no sent range fits any more clears the stored one, when
/// the row keeps the resource as sent (`source_fhir`).
fn sent_pregnancy_repick(
    r: &Observation,
    import_ref: Option<&str>,
    basis: &RefBasis,
    ctx: &JudgingContext,
    reviewed: Option<ReviewedRange>,
) -> Result<Option<(Observation, RefBasis)>> {
    let row = SentRow {
        resource: r.source_resource(),
        as_sent: r.source_fhir.is_some(),
        loinc: r.loinc.as_deref(),
        has_basis: r.basis().is_some(),
        range: StoredRange {
            low: r.ref_low,
            high: r.ref_high,
            text: r.printed_ref_range.clone(),
            applies: r.ref_applies.clone(),
        },
    };
    let picked = repick_sent_range(&row, ValuePart::of_import_ref(import_ref), basis, ctx, reviewed)?;
    Ok(picked.map(|(range, basis)| {
        let row = Observation {
            ref_low: range.low,
            ref_high: range.high,
            printed_ref_range: range.text,
            ref_applies: range.applies,
            ..r.clone()
        };
        (row, basis)
    }))
}

/// The range columns of a result.
#[derive(Debug, Clone, PartialEq)]
struct StoredRange {
    low: Option<Decimal>,
    high: Option<Decimal>,
    text: Option<String>,
    applies: Option<Value>,
}

/// A result a FHIR source sent, stored or waiting for review, with what picking its range again reads.
struct SentRow<'a> {
    resource: &'a Value,
    /// Whether `resource` is known to be the one the source sent.
    as_sent: bool,
    loinc: Option<&'a str>,
    /// Whether the result says itself where its range came from.
    has_basis: bool,
    range: StoredRange,
}

/// The one rule of [`sent_pregnancy_repick`], for a stored result and for one accepted from the review
/// queue ([`judge`], issue 573): its range and basis for the profile as `ctx` knows it.
fn repick_sent_range(
    r: &SentRow<'_>,
    part: ValuePart,
    basis: &RefBasis,
    ctx: &JudgingContext,
    reviewed: Option<ReviewedRange>,
) -> Result<Option<(StoredRange, RefBasis)>> {
    if basis.source != BoundsSource::Received || SENT_RANGES.read().ok().and_then(|r| *r).is_none() {
        return Ok(None);
    }
    let resource = r.resource;
    let ranges = sent_ranges(resource, part, r.loinc)?;
    match reviewed {
        Some(ReviewedRange::Removed) if !ranges.is_empty() => {
            let mut basis = basis.clone();
            basis.inactive = true;
            basis.pregnancy_range_sent |= crate::sent_pregnancy_range(&ranges);
            return Ok(Some((r.range.clone(), basis)));
        }
        Some(ReviewedRange::Typed(source)) => {
            let mut basis = basis.clone();
            basis.source = source;
            return Ok(Some((r.range.clone(), basis)));
        }
        _ => {}
    }
    // A range sent for a sex or an age is picked again too: a corrected sex at birth or birth date
    // can make another one apply, or none, as a fresh import would find (issue 518). An inactive
    // range is evidence only and stays. A row with no basis does not say whether a reviewer typed or
    // cleared its bounds: it is picked again only when they are ones its source sent.
    let for_pregnancy = crate::sent_pregnancy_range(&ranges);
    let bounded = r.range.low.is_some() || r.range.high.is_some();
    let numbers = (r.range.low, r.range.high);
    let two_scales = |range: &crate::SentRange| {
        bounded
            && range
                .conflicting
                .is_some_and(|(low, high)| (Some(low), Some(high)) == numbers)
    };
    let stored = |range: &&crate::SentRange| bounded && ((range.low, range.high) == numbers || two_scales(range));
    let sent_bounds = ranges.iter().any(|range| stored(&range));
    // never replaced, also beside a range for pregnancy: an inactive range, and bounds its source
    // never sent. Received bounds are stored as sent, so a reviewer typed those before rows had a
    // basis; a row re-derived since then says received, so the numbers tell and not the basis. Nor
    // the stored range when it is for a sex or an age that is not known now; a row that does not say
    // whom its range is for has one for everyone, or is an older row, so every sent one with its
    // bounds must need that fact
    let unknown = match &r.range.applies {
        Some(applies) => needs_unknown_demographic(applies, ctx),
        None => {
            sent_bounds
                && ranges.iter().filter(stored).all(|range| {
                    let applies = range.applies.clone().map(Value::Object);
                    applies.is_some_and(|applies| needs_unknown_demographic(&applies, ctx))
                })
        }
    };
    // the stored numbers are only those of ranges for someone else, or with their ends on two scales:
    // they stay stored and judge nothing, unless a range that applies takes their place (issue 532)
    let unfit = !basis.inactive
        && sent_bounds
        && ranges.iter().filter(stored).all(|range| {
            let applies = range.applies.clone().map(Value::Object);
            two_scales(range) || applies.is_some_and(|applies| for_someone_else(&applies, ctx))
        });
    let keep = basis.inactive || (bounded && !sent_bounds) || unknown;
    let for_some = !basis.inactive
        && (r.has_basis || sent_bounds)
        && ranges.iter().any(|range| {
            let applies = range.applies.as_ref();
            applies.is_some_and(|applies| applies.keys().any(|key| key != "pregnancy"))
        });
    if !for_pregnancy && !for_some && !unfit && !basis.unfit {
        return Ok(None);
    }
    let mut basis = basis.clone();
    basis.pregnancy_range_sent |= for_pregnancy;
    // the value's unit as its source sent it, as the importer read it
    let sent_code = value_ucum(
        ValueSource {
            resource: Some(resource),
            part,
            loinc: r.loinc,
            carried_ucum: None,
            unit_cleared: false,
        },
        ReviewedUnit::Stored,
    );
    let sent_display = ownhealth_core::fhir::value_part(resource, part, r.loinc)
        .and_then(|p| p.get("valueQuantity"))
        .and_then(|q| q.get("unit").or_else(|| q.get("code")))
        .and_then(Value::as_str);
    let value_unit = crate::units::unit_of(sent_code.as_deref(), sent_display);
    let lang = basis.lang.clone();
    let picked = crate::pick_sent_range_in(&ranges, ctx, value_unit.as_deref(), &lang);
    let now = StoredRange {
        low: picked.low,
        high: picked.high,
        text: picked.text.clone(),
        applies: picked.applies.clone().filter(|a| !a.is_empty()).map(Value::Object),
    };
    // received bounds are cleared only when the resource is known to be the one sent, which a row
    // stored before migration 1804 does not say; bounds sent beside a range for pregnancy alone stay
    // and those already kept as evidence
    let evidence = !for_some || !r.as_sent || basis.unfit;
    let nothing_better = (picked == crate::SentRange::default() && evidence) || two_scales(&picked);
    if now == r.range || keep || nothing_better {
        basis.unfit = unfit;
        return Ok(Some((r.range.clone(), basis)));
    }
    let mut repicked = sent_pick_basis(&picked, value_unit.as_deref(), &lang, Some(&basis));
    repicked.unit_cleared = basis.unit_cleared;
    repicked.pregnancy_range_sent = basis.pregnancy_range_sent;
    Ok(Some((now, repicked)))
}

/// [`sent_pregnancy_repick`] for a row that replaced a received one and kept its range: a person
/// corrected the value, so the row's source is theirs and it holds no resource. The range is picked
/// from the resource of the nearest FHIR row it replaces, for the profile as it is now and on the
/// date that row has: a correction that moves the date keeps the received range, so only a corrected
/// sex or birth date picks another. A range or bounds that person typed, or cleared, are never
/// received ones, so never picked again; an older row with neither a basis nor bounds does not say
/// which, and stays without a range for good, unless it still has the text its source sent alone.
async fn corrected_sent_repick(
    conn: &mut PgConnection,
    r: &Observation,
    basis: &RefBasis,
    sex_at_birth: Option<&str>,
    birth_date: Option<NaiveDate>,
) -> Result<Option<(Observation, RefBasis)>> {
    #[derive(sqlx::FromRow)]
    struct Sent {
        #[sqlx(flatten)]
        o: Observation,
        src_import_ref: Option<String>,
    }
    if basis.source != BoundsSource::Received || r.supersedes.is_none() {
        return Ok(None);
    }
    let sent: Option<Sent> = sqlx::query_as(
        "with recursive chain(id, supersedes, depth) as ( \
           select id, supersedes, 0 from observation where id = $1 \
           union all select o.id, o.supersedes, c.depth + 1 from observation o join chain c on o.id = c.supersedes) \
         select o.*, s.import_ref as src_import_ref from chain c join observation o on o.id = c.id \
         join src s on s.id = o.src_id where c.depth > 0 and s.kind = 'fhir_import' order by c.depth limit 1",
    )
    .bind(r.id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(sent) = sent else {
        return Ok(None);
    };
    let ctx = JudgingContext::new(sent.o.timing(), sex_at_birth, birth_date);
    // the corrected row, with the resource and the code that find the ranges its value was sent with.
    // One from before migration 1804 is read as its evidence gives it, and clears no range, as for the
    // received row itself
    let legacy = legacy_sent(&mut *conn, &sent.o).await?;
    let reviewed = if r.basis().is_some() {
        None
    } else if r.ref_low.is_none() && r.ref_high.is_none() {
        let sent_limits = sent.o.ref_low.is_some() || sent.o.ref_high.is_some();
        if sent_limits || r.printed_ref_range.is_none() {
            Some(ReviewedRange::Removed)
        } else if r.printed_ref_range != sent.o.printed_ref_range {
            Some(ReviewedRange::Typed(BoundsSource::Printed))
        } else {
            // a range sent as text alone has no limits to remove: the correction kept it
            reviewed_range(&mut *conn, &sent.o).await?
        }
    } else if (r.ref_low, r.ref_high) != (sent.o.ref_low, sent.o.ref_high) {
        Some(ReviewedRange::Typed(BoundsSource::Typed))
    } else {
        reviewed_range(&mut *conn, &sent.o).await?
    };
    let row = Observation {
        source_fhir: sent.o.source_fhir,
        fhir: legacy.unwrap_or(sent.o.fhir),
        loinc: sent.o.loinc,
        ..r.clone()
    };
    sent_pregnancy_repick(&row, sent.src_import_ref.as_deref(), basis, &ctx, reviewed)
}

/// What a person did to the range of a received row an older release stored, which has no basis to say
/// it (issue 532).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReviewedRange {
    /// Its limits were removed, or no record tells that they were not: none ever comes back.
    Removed,
    /// Its range was typed over the one it was sent with: its limits, or only its text.
    Typed(BoundsSource),
}

/// The [`ReviewedRange`] of `r`, a received row with no basis: its limits against those its review
/// item, or that of the nearest row it replaces, was queued with. An accept never changes that item.
/// None when they are the queued ones, and for a row no person accepted.
async fn reviewed_range(conn: &mut PgConnection, r: &Observation) -> Result<Option<ReviewedRange>> {
    if matches!(r.accepted_by.as_str(), "auto" | "import") {
        return Ok(None);
    }
    let bounded = r.ref_low.is_some() || r.ref_high.is_some();
    let queued: Option<Value> = sqlx::query_scalar(
        "with recursive chain(id, supersedes, depth) as ( \
           select id, supersedes, 0 from observation where id = $1 \
           union all select o.id, o.supersedes, c.depth + 1 from observation o join chain c on o.id = c.supersedes) \
         select ri.payload->'observation' from chain c join review_item ri on c.id = any(ri.result_ids) \
         where ri.profile_id = $2 and ri.status = 'accepted' and jsonb_typeof(ri.payload->'observation') = 'object' \
         order by c.depth, ri.decided_at desc nulls last limit 1",
    )
    .bind(r.id)
    .bind(r.profile_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(queued) = queued else {
        return Ok((!bounded && r.printed_ref_range.is_none()).then_some(ReviewedRange::Removed));
    };
    let bound = |key: &str| match &queued[key] {
        Value::String(text) => text.parse::<Decimal>().ok(),
        number => crate::text::exact_decimal(number),
    };
    let was = (bound("ref_low"), bound("ref_high"));
    let now = (r.ref_low, r.ref_high);
    // a text typed over the sent one is read as printed, as an edit of the text alone is read today
    let retyped = queued["printed_ref_range"].as_str() != r.printed_ref_range.as_deref();
    Ok(if !bounded && (was != now || r.printed_ref_range.is_none()) {
        Some(ReviewedRange::Removed)
    } else if was != now {
        Some(ReviewedRange::Typed(BoundsSource::Typed))
    } else {
        retyped.then_some(ReviewedRange::Typed(BoundsSource::Printed))
    })
}

/// Whether the unit of a kept reference bound is known or cannot be told.
///
/// Distinguishes a bound that is genuinely unitless (`Known(None)`, e.g. from a stored `RefBasis`,
/// `REF_BASIS_UNITLESS_EXTENSION`, or a known unitless analyte such as INR/pH) from a legacy
/// queued FHIR item where neither the source value nor the range carried any unit (`Unknown`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum KeptUnit {
    Known(Option<String>),
    Unknown,
}

/// The unit a source sent the kept bound with: that of every sent range with that bound, when they
/// agree (a range sent with no unit is on the value's scale, as the importer reads it); `Unknown`
/// when no sent range has it, when they disagree, or when a legacy item omits units on both the
/// value and the range and is neither explicitly unitless nor a known unitless analyte.
fn kept_sent_unit(
    ranges: &[crate::SentRange],
    kept: &ownhealth_core::observations::KeptBound,
    value_unit: Option<&str>,
    known_unitless: bool,
) -> KeptUnit {
    let mut resolved = ranges
        .iter()
        .filter(|r| if kept.high { r.high } else { r.low } == Some(kept.value))
        .map(|r| {
            if r.unitless_bounds {
                KeptUnit::Known(None)
            } else if let Some(u) = r.unit.clone().or_else(|| value_unit.map(str::to_string)) {
                KeptUnit::Known(Some(u))
            } else if known_unitless {
                KeptUnit::Known(None)
            } else {
                KeptUnit::Unknown
            }
        });
    let Some(KeptUnit::Known(first)) = resolved.next() else {
        return KeptUnit::Unknown;
    };
    if resolved.all(|u| matches!(u, KeptUnit::Known(ref u) if crate::units::same_scale(u.as_deref(), first.as_deref())))
    {
        KeptUnit::Known(first)
    } else {
        KeptUnit::Unknown
    }
}

/// The unit the FHIR source originally sent with the row's value (ignoring any reviewer unit
/// edit), read through `value_ucum` and the sent `valueQuantity`. Never falls back to the
/// reviewer's edited `obs.printed_unit` when the sent value carried no unit.
fn original_fhir_value_unit(obs: &ObservationIn, part: Option<ValuePart>) -> Option<String> {
    let orig_source = value_ucum(
        ValueSource::committing(obs, part),
        ReviewedUnit::Edit(&Edited::default()),
    );
    let orig_display = part
        .and(obs.fhir.as_ref().map(Received::sent))
        .and_then(|r| ownhealth_core::fhir::value_part(r, part.unwrap_or_default(), obs.loinc.as_deref()))
        .and_then(|p| p.get("valueQuantity"))
        .and_then(|q| {
            q.get("unit")
                .and_then(Value::as_str)
                .or_else(|| q.get("code").and_then(Value::as_str))
        });
    crate::units::unit_of(orig_source.as_deref(), orig_display)
}

/// The unit a FHIR source sent for a legacy row's stored `(low, high)` bounds, when every matching
/// sent range agrees on scale; none when matching ranges disagree on scale or none match.
fn sent_bounds_unit(
    ranges: &[crate::SentRange],
    low: Option<Decimal>,
    high: Option<Decimal>,
    orig_value_unit: Option<&str>,
) -> Option<Option<String>> {
    let mut units = ranges.iter().filter(|r| (r.low, r.high) == (low, high)).map(|r| {
        if r.unitless_bounds {
            None
        } else {
            r.unit.clone().or_else(|| orig_value_unit.map(str::to_string))
        }
    });
    let first = units.next()?;
    units
        .all(|u| crate::units::same_scale(u.as_deref(), first.as_deref()))
        .then_some(first)
}

/// Recompute `unit_ucum`, `unit_canonical`, and `value_canonical` from the row's current
/// `value_num`, `value_unit`, and `alias_group` without overwriting `loinc` / `alias_group`.
pub fn derive_canonical_fields(obs: &mut ObservationIn, value_unit: Option<String>) -> Result<()> {
    let unit_ucum = crate::units::read_unit(value_unit.as_deref(), crate::units::UnitOrigin::UcumCode);
    let canonical = crate::canonical_unit(&obs.alias_group).filter(|unit| !unit.is_empty());
    let value_canonical = match (obs.value_num, unit_ucum.as_deref(), canonical.as_deref()) {
        (Some(value), Some(from), Some(to)) => crate::convert(value, from, to, &obs.alias_group)?,
        _ => None,
    };
    obs.unit_ucum = unit_ucum;
    obs.value_canonical = value_canonical;
    obs.unit_canonical = canonical;
    Ok(())
}

/// Strip thousands-separator commas (a comma followed by exactly 3 digits, starting with `[1-9]`,
/// e.g. `1,200` -> `1200` or `1,200,000` -> `1200000`) from a typed range string, returning `Some`
/// only when every comma-containing numeric token is a standalone valid thousands-grouped integer
/// (never matching after `.`/`,`/word chars like `1.2,000` and never mixing decimal-comma like
/// `0,350` with thousands-comma like `4,940` in the same range).
fn strip_thousands_commas(text: &str) -> Option<String> {
    use regex::Regex;
    use std::sync::LazyLock;

    static NUM_TOKEN: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"[0-9][0-9.,]*").ok());
    static THOUSANDS: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^[1-9]\d{0,2}(?:,\d{3})+$").ok());
    let (Some(num_token), Some(thousands)) = (NUM_TOKEN.as_ref(), THOUSANDS.as_ref()) else {
        return None;
    };

    let bytes = text.as_bytes();
    let mut has_thousands = false;
    for m in num_token.find_iter(text) {
        let tok = m.as_str();
        if !tok.contains(',') {
            continue;
        }
        // Reject tokens immediately preceded or followed by a word char, `.` or `,`.
        let prev_bad = m.start() > 0 && bytes[m.start() - 1].is_ascii_alphanumeric()
            || (m.start() > 0 && matches!(bytes[m.start() - 1], b'_' | b'.' | b','));
        let next_bad = m.end() < bytes.len()
            && (bytes[m.end()].is_ascii_alphanumeric() || matches!(bytes[m.end()], b'_' | b'.' | b','));
        if prev_bad || next_bad || !thousands.is_match(tok) {
            return None;
        }
        has_thousands = true;
    }
    if !has_thousands {
        return None;
    }
    Some(
        num_token
            .replace_all(text, |caps: &regex::Captures<'_>| {
                let tok = &caps[0];
                if tok.contains(',') {
                    tok.replace(',', "")
                } else {
                    tok.to_string()
                }
            })
            .into_owned(),
    )
}

/// Extract the numeric/comparator core of a typed reference-range string, trying both numeric
/// grammars on the full text first (`parse_manual_range` and thousands-grouped integers like
/// `1,200,000 - 2,200,000`), and stripping a trailing display unit token (e.g. `"100 - 130 mmHg"`
/// -> `"100 - 130"`) ONLY when that tail reads as `Display` on the same scale as `value_unit`.
fn typed_bounds_core<'a>(text: &'a str, value_unit: Option<&str>) -> Option<&'a str> {
    if crate::text::parse_manual_range(text).is_some()
        || strip_thousands_commas(text).is_some_and(|t| crate::text::parse_manual_range(&t).is_some())
    {
        return Some(text);
    }
    let trimmed = text.trim();
    let (prefix, tail) = trimmed.rsplit_once(char::is_whitespace)?;
    let bare_number = tail
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '+' | '-'));
    if bare_number
        || !tail
            .chars()
            .any(|c| c.is_alphabetic() || matches!(c, '%' | '°' | 'µ' | 'μ'))
    {
        return None;
    }
    let tail_unit = crate::units::read_unit(Some(tail), crate::units::UnitOrigin::Display)?;
    if !crate::units::same_scale(Some(&tail_unit), value_unit) {
        return None;
    }
    Some(prefix.trim())
}

/// Parse typed reference-range text (with an optional trailing display unit token on the same scale
/// as `value_unit`) into its candidate [`RefRange`] readings. When the text contains a
/// comma-thousands group (a comma followed by exactly 3 digits, e.g. `1,200 - 2,200`), returns both
/// the decimal-comma reading (`1.2 - 2.2`) and the thousands-comma reading (`1200 - 2200`) so typed
/// bounds disambiguate them.
pub fn parse_typed_bounds_candidates(text: &str, value_unit: Option<&str>) -> Vec<RefRange> {
    let Some(core) = typed_bounds_core(text, value_unit) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(primary) = crate::text::parse_manual_range(core) {
        out.push(primary);
    }
    if let Some(thousands_text) = strip_thousands_commas(core)
        && let Some(alt) = crate::text::parse_manual_range(&thousands_text)
        && !out.iter().any(|r| (r.low, r.high) == (alt.low, alt.high))
    {
        out.push(alt);
    }
    out
}

/// Parse typed reference-range text (with an optional trailing display unit token on the same scale
/// as `value_unit`) using the shared typed-range reader.
pub fn parse_typed_bounds_text(text: &str, value_unit: Option<&str>) -> Option<RefRange> {
    parse_typed_bounds_candidates(text, value_unit).into_iter().next()
}

fn validate_typed_bounds(
    printed_ref_range: Option<&str>,
    ref_low: Option<Decimal>,
    ref_high: Option<Decimal>,
    value_unit: Option<&str>,
) -> Result<()> {
    if let Some(text) = printed_ref_range {
        let candidates = parse_typed_bounds_candidates(text, value_unit);
        if candidates.is_empty() {
            return Err(Error::Invalid("Reference range could not be understood.".into()));
        }
        if !candidates.iter().any(|c| (c.low, c.high) == (ref_low, ref_high)) {
            return Err(Error::Invalid(
                "The reference range and the typed bounds disagree.".into(),
            ));
        }
    }
    Ok(())
}

fn validate_kept_bound(
    obs: &ObservationIn,
    edited: &Edited,
    part: Option<ValuePart>,
    value_unit: Option<&str>,
    orig_fhir_unit: Option<&str>,
) -> Result<()> {
    let Some(kept) = &edited.kept_bound else {
        return Ok(());
    };
    let sent = part.and(obs.fhir.as_ref().map(Received::sent));
    let part = part.unwrap_or_default();
    let known_unitless = crate::resolve::effective_unit(&obs.alias_group, None, false, None).is_some();
    let unit = match (&kept.unit, sent) {
        (Some(unit), _) => KeptUnit::Known(unit.clone()),
        // a row queued before its basis was stored: the unit its source sent the bound with
        (None, Some(resource)) => {
            let ranges = sent_ranges(resource, part, obs.loinc.as_deref())?;
            kept_sent_unit(&ranges, kept, orig_fhir_unit, known_unitless)
        }
        // printed or typed bounds of a row with no basis were read in the pre-edit value's unit
        (None, None) => {
            if edited.unit {
                match UnitInput::from_pair(edited.previous_unit_ucum.as_deref(), edited.previous_display.as_deref())
                    .and_then(UnitInput::resolve)
                {
                    Some(prev) => KeptUnit::Known(Some(prev)),
                    None if known_unitless => KeptUnit::Known(None),
                    None => KeptUnit::Unknown,
                }
            } else {
                KeptUnit::Known(value_unit.map(str::to_string))
            }
        }
    };
    match unit {
        KeptUnit::Known(unit) if crate::units::same_scale(unit.as_deref(), value_unit) => Ok(()),
        KeptUnit::Known(unit) => Err(Error::Invalid(format!(
            "The kept reference bound is in {}, not in the value's unit: type both bounds, or clear the other one.",
            unit.as_deref().unwrap_or("no unit")
        ))),
        KeptUnit::Unknown => Err(Error::Invalid(
            "The unit of the kept reference bound cannot be told: type both bounds, or clear the other one.".into(),
        )),
    }
}

fn judge_non_lab(mut obs: ObservationIn, part: Option<ValuePart>, edited: &Edited) -> Result<ObservationIn> {
    // a row queued with a placeholder as its code, or proposed with one, has no code (issue 593)
    obs.drop_placeholder_code();
    let received = part.is_some();
    let mut orig_src = ValueSource::committing(&obs, part);
    orig_src.carried_ucum = None;
    orig_src.unit_cleared = false;
    let orig_fhir_unit = value_ucum(orig_src, ReviewedUnit::Stored).filter(|c| crate::units::is_strict_ucum(c));
    let explicit_code = if edited.unit {
        edited.ucum.clone()
    } else {
        value_ucum(ValueSource::committing(&obs, part), ReviewedUnit::Edit(edited))
            .filter(|c| crate::units::is_strict_ucum(c))
    };
    let non_lab_unit = crate::units::unit_of(explicit_code.as_deref(), obs.printed_unit.as_deref());
    let orig_fhir_display = original_fhir_value_unit(&obs, part);
    validate_kept_bound(
        &obs,
        edited,
        part,
        non_lab_unit.as_deref(),
        orig_fhir_display.as_deref(),
    )?;
    if edited.bounds {
        validate_typed_bounds(
            obs.printed_ref_range.as_deref(),
            obs.ref_low,
            obs.ref_high,
            non_lab_unit.as_deref(),
        )?;
    }
    if edited.unit || edited.bounds {
        let mut basis = if edited.bounds {
            let mut b = read_basis(
                BoundsSource::Typed,
                UnitInput::from_stored(non_lab_unit.as_deref()),
                "en",
            );
            if let Some(prev) = obs.ref_basis.as_ref() {
                b.keep_identity = prev.keep_identity;
                b.keep_method = prev.keep_method;
                b.method_derived = prev.method_derived;
                b.carried_ucum.clone_from(&prev.carried_ucum);
                b.reexpressed = prev.reexpressed;
                b.unit_cleared = prev.unit_cleared;
            }
            b
        } else {
            obs.ref_basis.clone().unwrap_or_else(|| {
                read_basis(
                    if received {
                        BoundsSource::Received
                    } else {
                        BoundsSource::Printed
                    },
                    UnitInput::from_stored(orig_fhir_unit.as_deref().or(non_lab_unit.as_deref())),
                    "en",
                )
            })
        };
        if edited.unit {
            basis.carried_ucum = carried_ucum_for(edited.ucum.as_deref(), obs.printed_unit.as_deref()).or_else(|| {
                received
                    .then(|| non_lab_unit.clone())
                    .flatten()
                    .filter(|u| Some(u.as_str()) != orig_fhir_unit.as_deref())
            });
            basis.unit_cleared =
                received && edited.ucum.is_none() && crate::units::is_absent_unit(obs.printed_unit.as_deref());
            basis.reexpressed =
                edited.archive_reexpression && !edited.display_unit_sent && basis.carried_ucum.is_some();
            if !edited.bounds
                && (obs.ref_low.is_some() || obs.ref_high.is_some())
                && let (Some(from_u), Some(to_u)) = (basis.unit.as_deref(), non_lab_unit.as_deref())
                && from_u != to_u
            {
                let conv = |v: Option<Decimal>| -> Result<Option<Decimal>> {
                    match v {
                        Some(v) => crate::convert(v, from_u, to_u, &obs.alias_group),
                        None => Ok(None),
                    }
                };
                let low = conv(obs.ref_low)?;
                let high = conv(obs.ref_high)?;
                if (obs.ref_low.is_none() || low.is_some()) && (obs.ref_high.is_none() || high.is_some()) {
                    obs.ref_low = low;
                    obs.ref_high = high;
                    basis.unit = Some(to_u.to_string());
                    basis.unit_display_only = UnitInput::from_stored(Some(to_u))
                        .and_then(UnitInput::as_ucum)
                        .is_none();
                }
            }
        }
        obs.ref_basis = Some(basis);
    }
    Ok(obs)
}

/// A lab result a review item holds, as accepting the item now stores it when nothing is edited: what
/// the review card shows once the profile was corrected (issue 573). None when the payload holds no such
/// result, or one that cannot be judged as it stands: its item is then shown as it was queued.
pub(crate) async fn held_result_now(
    conn: &mut PgConnection,
    obs: ObservationIn,
    timing: EffectiveTiming,
    part: Option<ValuePart>,
) -> Result<Option<ObservationIn>> {
    if obs.category != "laboratory" {
        return Ok(None);
    }
    match judge(conn, obs, timing, part, &Edited::default()).await {
        Ok(obs) => Ok(Some(obs)),
        Err(Error::Invalid(_) | Error::NotImplemented(_) | Error::Db(sqlx::Error::RowNotFound)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The range and flag checks of `obs`, a result [`held_result_now`] judged.
pub(crate) async fn held_range_checks(
    conn: &mut PgConnection,
    obs: &ObservationIn,
    timing: EffectiveTiming,
    part: Option<ValuePart>,
) -> Result<Vec<Check>> {
    let Some(basis) = obs.ref_basis.as_ref() else {
        return Ok(Vec::new());
    };
    let ctx = JudgingContext::load(conn, obs.profile_id, timing).await?;
    let source = value_ucum(ValueSource::committing(obs, part), ReviewedUnit::Stored);
    let resolved = resolve_stored_range(&RangeInput::committing(obs, basis, source.as_deref()), &ctx)?;
    let (_, told) = crate::interpretation(&crate::JudgeIn {
        value: obs.value_num,
        comparator: obs.value_cmp.as_deref(),
        text_code: obs.value_code.as_deref(),
        printed_value: Some(&obs.printed_value),
        range: resolved.range(),
        printed_flag: obs.printed_flag.as_deref(),
    });
    Ok(resolved.check().cloned().into_iter().chain(told).collect())
}

/// The judge every lab writer that commits through core runs a row through (registered with
/// [`register_judge`]; the demo seeder calls it directly): the row as rederive would store it.
pub fn judge<'c>(
    conn: &'c mut PgConnection,
    mut obs: ObservationIn,
    timing: EffectiveTiming,
    part: Option<ValuePart>,
    edited: &'c Edited,
) -> BoxFuture<'c, Result<ObservationIn>> {
    Box::pin(async move {
        if obs.category != "laboratory" {
            return judge_non_lab(obs, part, edited);
        }
        // a row a FHIR source sent: its codes are received truth, and its value's unit is read on
        // the part of the resource it came from
        let received = part.is_some();
        let (doc_lang, provider, household_id): (Option<String>, Option<String>, Uuid) = sqlx::query_as(
            "select d.language, d.provider_name, p.household_id from profile p \
             left join document d on d.id = $2 where p.id = $1",
        )
        .bind(obs.profile_id)
        .bind(obs.document_id)
        .fetch_one(&mut *conn)
        .await?;
        let doc_lang = edited
            .lang
            .as_deref()
            .map(|l| known_lang(Some(l)))
            .unwrap_or_else(|| known_lang(doc_lang.as_deref()));
        // archive approval opt-in: reconcile an explicit analyte identity edit (`loinc` /
        // `alias_group`) against the LOINC table and keep the reviewer's chosen analyte
        if edited.archive_reexpression
            && (edited.loinc || edited.alias_group)
            && let Some(code) = obs.loinc.as_deref().and_then(|code| tables::loinc_codes().get(code))
        {
            if edited.loinc && !edited.alias_group {
                obs.alias_group.clone_from(&code.alias_group);
            } else if edited.alias_group && obs.alias_group != code.alias_group {
                if edited.loinc {
                    return Err(Error::Invalid("This LOINC code uses a different analyte group.".into()));
                }
                obs.loinc = None;
            }
        }
        let stored_keep_identity = obs.ref_basis.as_ref().is_some_and(|b| b.keep_identity);
        let keep_method = if edited.method {
            obs.method.is_some()
        } else {
            obs.ref_basis.as_ref().is_some_and(|b| b.keep_method)
        };
        let identity_changed = edited.name || edited.loinc || edited.alias_group;
        if !edited.archive_reexpression
            && identity_changed
            && let Some(b) = obs.ref_basis.as_mut()
        {
            b.keep_identity = false;
        }
        let identity_edited = edited.keep_identity
            || (edited.archive_reexpression && (edited.loinc || edited.alias_group))
            || (stored_keep_identity && !identity_changed);
        let pin_identity = edited.pin_identity
            || (edited.archive_reexpression && (edited.loinc || edited.alias_group))
            || (stored_keep_identity && !identity_changed);
        let analyte_changed = edited.archive_reexpression
            && edited
                .previous_alias_group
                .as_deref()
                .is_some_and(|prev| prev != obs.alias_group);
        // a code a reviewer gave must name a unit we read, on the scale of the display unit
        if edited.unit
            && let Some(code) = &edited.ucum
        {
            let read = crate::units::read_unit(Some(code), crate::units::UnitOrigin::UcumCode);
            if read.is_none() {
                return Err(Error::Invalid(format!(
                    "unit_ucum: {code:?} is not a UCUM unit we read"
                )));
            }
            if edited.display_unit_sent
                && !crate::units::same_scale(
                    crate::units::read_unit(obs.printed_unit.as_deref(), crate::units::UnitOrigin::Display).as_deref(),
                    read.as_deref(),
                )
            {
                return Err(Error::Invalid(
                    "unit_ucum and printed_unit name units on different scales.".into(),
                ));
            }
        }
        // the unit the value is on: the code a reviewer gave, else (unit untouched) the code the
        // source sent with the row's part; a new display unit alone is read as printed
        let source = value_ucum(ValueSource::committing(&obs, part), ReviewedUnit::Edit(edited));
        let value_unit = crate::units::unit_of(source.as_deref(), obs.printed_unit.as_deref());
        // the original FHIR value unit (before any reviewer unit edit), used when interpreting
        // unitless received bounds or re-picking sent ranges on a date change
        let orig_fhir_unit = original_fhir_value_unit(&obs, part);
        // the resource a FHIR source sent the row in, read on the part the row's value came from
        let sent = part.and(obs.fhir.as_ref().map(Received::sent));
        // a bound kept beside a typed one is stored and judged in the value's unit with it: it must
        // have been read on the value's scale
        validate_kept_bound(&obs, edited, part, value_unit.as_deref(), orig_fhir_unit.as_deref())?;
        let part = part.unwrap_or_default();
        // the language the range is read in: the one its basis names, else its resource's or report's
        let resource = obs
            .fhir
            .as_ref()
            .map(Received::sent)
            .filter(|r| received && r.get("language").is_some());
        let lang = match (&obs.ref_basis, resource) {
            (Some(basis), _) => known_lang(Some(&basis.lang)),
            (None, Some(resource)) => resource_language(resource),
            (None, None) => doc_lang,
        };
        let ctx = JudgingContext::load(&mut *conn, obs.profile_id, timing).await?;
        let (mut unfit, mut pregnancy_range_sent) = (false, false);
        // a received range picked for a sex or an age is picked again, as the importer picks it, when
        // a reviewer moves the row's date: the age it applies to is the age on the new date. Bounds
        // or a range text a reviewer gave stay theirs
        if edited.date
            && !edited.bounds
            && !edited.range
            && let Some(resource) = sent
            && obs
                .ref_basis
                .as_ref()
                .is_none_or(|b| b.source == BoundsSource::Received)
        {
            let ranges = sent_ranges(resource, part, obs.loinc.as_deref())?;
            let picked = crate::pick_sent_range_in(&ranges, &ctx, orig_fhir_unit.as_deref(), lang);
            let mut basis = sent_pick_basis(&picked, orig_fhir_unit.as_deref(), lang, obs.ref_basis.as_ref());
            // the resource sent a range for pregnancy: the judge decides on the new date whether
            // it is assumed away or leaves the row unjudged (issue 432)
            basis.pregnancy_range_sent = crate::sent_pregnancy_range(&ranges);
            obs.ref_low = picked.low;
            obs.ref_high = picked.high;
            obs.printed_ref_range = picked.text;
            obs.ref_applies = picked.applies.filter(|a| !a.is_empty()).map(Value::Object);
            obs.ref_basis = Some(basis);
        } else if !edited.bounds
            && !edited.range
            && let Some(resource) = sent
        {
            // the sex at birth or the birth date can have been corrected while the row waited, and an
            // older release queued the first range sent, whoever it was for: the range is picked as
            // rederive picks it for a stored row (issue 573)
            let has_basis = obs.ref_basis.is_some();
            let basis = obs.ref_basis.clone().unwrap_or_else(|| {
                read_basis(
                    BoundsSource::Received,
                    UnitInput::from_stored(orig_fhir_unit.as_deref()),
                    lang,
                )
            });
            let row = SentRow {
                resource,
                // limits an older release queued stay as evidence, as they do on a row it stored
                as_sent: has_basis,
                loinc: obs.loinc.as_deref(),
                has_basis,
                range: StoredRange {
                    low: obs.ref_low,
                    high: obs.ref_high,
                    text: obs.printed_ref_range.clone(),
                    applies: obs.ref_applies.clone(),
                },
            };
            if let Some((now, basis)) = repick_sent_range(&row, part, &basis, &ctx, None)? {
                if has_basis || now != row.range {
                    obs.ref_low = now.low;
                    obs.ref_high = now.high;
                    obs.printed_ref_range = now.text;
                    obs.ref_applies = now.applies;
                    obs.ref_basis = Some(basis);
                } else {
                    // same limits, and the row does not say their unit: that is read below
                    (unfit, pregnancy_range_sent) = (basis.unfit, basis.pregnancy_range_sent);
                }
            }
        }
        let printed_bounds = match &obs.ref_basis {
            Some(b) => b.source == BoundsSource::Printed,
            None => !received,
        };
        // archive approval opt-in: when a reviewer re-expresses the unit of a printed row that
        // already had structured bounds on another scale (for example mg/dL -> mmol/L on a PDF
        // reading), convert both bounds into the saved unit while preserving the printed range
        // text; clear both if they cannot be converted
        let mut converted_printed = false;
        let mut unconvertible_printed = false;
        let prev_resolved_unit =
            UnitInput::from_pair(edited.previous_unit_ucum.as_deref(), edited.previous_display.as_deref())
                .and_then(UnitInput::resolve);
        if edited.archive_reexpression
            && edited.unit
            && !edited.bounds
            && !edited.range
            && !analyte_changed
            && printed_bounds
            && (obs.ref_low.is_some() || obs.ref_high.is_some())
            && let Some(from) = prev_resolved_unit.as_deref()
            && !crate::units::same_scale(Some(from), value_unit.as_deref())
        {
            let convert_bound = |value: Option<Decimal>| match (value, value_unit.as_deref()) {
                (None, _) => Some(None),
                (Some(value), Some(to)) => crate::convert(value, from, to, &obs.alias_group)
                    .ok()
                    .flatten()
                    .map(Some),
                _ => None,
            };
            if let Some((low, high)) = convert_bound(obs.ref_low).zip(convert_bound(obs.ref_high)) {
                obs.ref_low = low;
                obs.ref_high = high;
                converted_printed = true;
            } else {
                obs.ref_low = None;
                obs.ref_high = None;
                obs.ref_applies = None;
                unconvertible_printed = true;
            }
        }
        let reread_printed = edited.unit && printed_bounds && !converted_printed && !unconvertible_printed;
        let mut basis = if edited.bounds {
            // typed bounds: a typed range, which reads the same in every unit
            read_basis(
                BoundsSource::Typed,
                UnitInput::from_stored(value_unit.as_deref()),
                RANGE_DEFAULT_LANG,
            )
        } else if unconvertible_printed {
            // the printed range stays on its original unit's scale so it does not judge the new unit
            match obs.ref_basis.as_ref().and_then(|b| b.unit.as_deref()) {
                Some(prev_unit) => read_basis(BoundsSource::Printed, UnitInput::from_stored(Some(prev_unit)), lang),
                None => read_basis(
                    BoundsSource::Printed,
                    UnitInput::from_pair(edited.previous_unit_ucum.as_deref(), edited.previous_display.as_deref()),
                    lang,
                ),
            }
        } else if edited.range || reread_printed || converted_printed {
            // a range text a reviewer edited is read now as printed, in the value's unit; so is the
            // printed range of a row whose unit a reviewer corrected, since the range was printed
            // for the unit the reviewer read off the report (received and typed bounds keep theirs)
            read_basis(
                BoundsSource::Printed,
                UnitInput::from_stored(value_unit.as_deref()),
                lang,
            )
        } else {
            match obs.ref_basis.clone() {
                // normalize a basis written outside this crate without re-parsing an already
                // resolved UCUM unit as display text, preserving `inactive`, `keep_identity`,
                // and `carried_ucum`
                Some(basis) => {
                    let mut b = read_basis(basis.source, UnitInput::from_stored(basis.unit.as_deref()), &basis.lang);
                    b.inactive = basis.inactive;
                    b.unfit = basis.unfit;
                    b.keep_identity = basis.keep_identity;
                    b.keep_method = basis.keep_method;
                    b.method_derived = basis.method_derived;
                    // the resource's fact, never the last judgement's (issue 432): the judge decides
                    // again on this edit whether it is assumed away or leaves the row unjudged
                    b.pregnancy_range_sent = basis.pregnancy_range_sent_beside();
                    b.carried_ucum = basis.carried_ucum;
                    b.reexpressed = basis.reexpressed;
                    b.unit_cleared = basis.unit_cleared;
                    b
                }
                None => {
                    if received {
                        if let Some(resource) = sent
                            && (obs.ref_low.is_some() || obs.ref_high.is_some())
                        {
                            let ranges = sent_ranges(resource, part, obs.loinc.as_deref())?;
                            match sent_bounds_unit(&ranges, obs.ref_low, obs.ref_high, orig_fhir_unit.as_deref()) {
                                Some(unit) => {
                                    read_basis(BoundsSource::Received, UnitInput::from_stored(unit.as_deref()), lang)
                                }
                                None => {
                                    // Matching ranges disagree on scale (or none match): keep bounds
                                    // as evidence only without judging against them.
                                    let mut b = read_basis(
                                        BoundsSource::Received,
                                        UnitInput::from_stored(orig_fhir_unit.as_deref()),
                                        lang,
                                    );
                                    b.inactive = true;
                                    b
                                }
                            }
                        } else {
                            read_basis(
                                BoundsSource::Received,
                                UnitInput::from_stored(orig_fhir_unit.as_deref()),
                                lang,
                            )
                        }
                    } else {
                        read_basis(
                            BoundsSource::Printed,
                            UnitInput::from_stored(value_unit.as_deref()),
                            lang,
                        )
                    }
                }
            }
        };
        basis.unfit |= unfit;
        basis.pregnancy_range_sent |= pregnancy_range_sent;
        basis.carried_ucum = if edited.unit {
            carried_ucum_for(edited.ucum.as_deref(), obs.printed_unit.as_deref()).or_else(|| {
                // On a received FHIR row whose immutable `source_fhir` still carries the original
                // `valueQuantity.code`, a reviewer unit edit (even when the new code matches
                // `printed_unit`) must record `carried_ucum` so `explicit_ucum` overrides the
                // original FHIR code on trend, rules, and rederive.
                received.then(|| value_unit.clone()).flatten().filter(|u| {
                    let mut orig_src = ValueSource::committing(&obs, received.then_some(part));
                    orig_src.carried_ucum = None;
                    orig_src.unit_cleared = false;
                    let orig_code = value_ucum(orig_src, ReviewedUnit::Stored);
                    Some(u.as_str()) != orig_code.as_deref()
                })
            })
        } else {
            carried_ucum_for(source.as_deref(), obs.printed_unit.as_deref())
        };
        basis.reexpressed = if edited.unit {
            edited.archive_reexpression && !edited.display_unit_sent && basis.carried_ucum.is_some()
        } else {
            obs.ref_basis.as_ref().is_some_and(|b| b.reexpressed) && basis.carried_ucum.is_some()
        };
        basis.unit_cleared = if edited.unit {
            received && edited.ucum.is_none() && crate::units::is_absent_unit(obs.printed_unit.as_deref())
        } else {
            obs.ref_basis.as_ref().is_some_and(|b| b.unit_cleared)
        };
        if edited.bounds {
            // a range typed beside the bounds must say what the bounds say
            validate_typed_bounds(
                obs.printed_ref_range.as_deref(),
                obs.ref_low,
                obs.ref_high,
                value_unit.as_deref(),
            )?;
        }
        let clear_analyte_bounds = analyte_changed && !edited.bounds && !edited.range;
        let resolved = if clear_analyte_bounds {
            // the printed range text belonged to the original analyte: preserve the print as
            // evidence only (`inactive = true`), clear both structured bounds, and do not
            // interpret the new analyte against the old range now or on future rederive
            obs.ref_low = None;
            obs.ref_high = None;
            obs.ref_applies = None;
            let mut inactive_basis = basis.clone();
            inactive_basis.inactive = true;
            obs.ref_basis = Some(inactive_basis);
            None
        } else {
            let input = if edited.bounds || edited.range || reread_printed {
                let mut fresh = RangeInput::fresh(
                    obs.printed_ref_range.as_deref(),
                    obs.value_num,
                    source.as_deref(),
                    obs.printed_unit.as_deref(),
                    &basis,
                );
                if edited.bounds {
                    fresh.ref_low = obs.ref_low;
                    fresh.ref_high = obs.ref_high;
                }
                fresh
            } else {
                RangeInput::committing(&obs, &basis, source.as_deref())
            };
            let resolved = resolve_stored_range(&input, &ctx)?;
            obs.ref_low = resolved.ref_low();
            obs.ref_high = resolved.ref_high();
            obs.ref_applies = resolved.ref_applies();
            obs.ref_basis = Some(resolved.basis().clone());
            Some(resolved)
        };
        if let Some(b) = obs.ref_basis.as_mut() {
            b.keep_method = keep_method;
        }
        if identity_edited {
            // keep the reviewer's chosen analyte identity (or proposal identity); persist
            // `keep_identity` on `ref_basis` only when `pin_identity` is set so unmapped
            // proposals still pick up future table updates on `rederive`
            if pin_identity && let Some(b) = obs.ref_basis.as_mut() {
                b.keep_identity = true;
            }
            let canonical_unit_input =
                UnitInput::from_pair(source.as_deref(), obs.printed_unit.as_deref()).and_then(UnitInput::as_ucum);
            let keep_unreadable = received && !edited.unit && canonical_unit_input.is_none();
            derive_canonical_fields(&mut obs, canonical_unit_input)?;
            if keep_unreadable {
                obs.unit_ucum = source.clone();
            }
            obs.interpretation = if let Some(resolved) = &resolved {
                let (interpretation, _) = crate::interpretation(&crate::JudgeIn {
                    value: obs.value_num,
                    comparator: obs.value_cmp.as_deref(),
                    text_code: obs.value_code.as_deref(),
                    printed_value: Some(&obs.printed_value),
                    range: resolved.range(),
                    printed_flag: obs.printed_flag.as_deref(),
                });
                stored_flag(interpretation, resolved.basis(), obs.printed_flag.as_deref())
            } else {
                None
            };
            obs.derivation_version = derivation_version();
            return Ok(obs);
        }
        let Some(resolved) = resolved else {
            return Ok(obs);
        };
        // the derived layer rederive stores for the row as it is committed: `source` comes solely
        // from `explicit_ucum` (FHIR sent, carried, or reviewer-entered), which is a property of
        // the measurement and survives analyte renames; derived `obs.unit_ucum` never enters here.
        let layer_unit = UnitInput::from_pair(source.as_deref(), obs.printed_unit.as_deref());
        let derived = derived_layer(
            &mut *conn,
            &LayerIn {
                printed_name: &obs.printed_name,
                renamed: edited.name,
                code_given: edited.loinc || edited.alias_group,
                unit: layer_unit,
                value_num: obs.value_num,
                value_cmp: obs.value_cmp.as_deref(),
                value_code: obs.value_code.as_deref(),
                printed_value: &obs.printed_value,
                printed_flag: obs.printed_flag.as_deref(),
                specimen: obs.specimen.as_deref(),
                method: obs.method.as_deref(),
                method_edited: keep_method,
                // an edit of the range, bounds or unit may have cleared the basis: its origin
                // before the edit still holds
                method_derived: edited.previous_method_derived
                    || obs.ref_basis.as_ref().is_some_and(|b| b.method_derived),
                loinc: obs.loinc.as_deref(),
                received,
                lang: doc_lang,
                provider: provider.as_deref(),
                household_id,
                profile_id: obs.profile_id,
            },
            &resolved,
        )
        .await?;
        match derived.map(|(d, _, method_derived)| (d, method_derived)) {
            Some((d, method_derived)) => {
                if let Some(b) = obs.ref_basis.as_mut() {
                    b.method_derived = !keep_method && method_derived;
                }
                if !edited.archive_reexpression {
                    let loinc_overridden = edited.loinc && d.loinc != obs.loinc;
                    let group_overridden = edited.alias_group && d.alias_group != obs.alias_group;
                    if loinc_overridden && group_overridden {
                        return Err(Error::Invalid(
                            "loinc and alias_group cannot be changed here: they are derived from the observation."
                                .into(),
                        ));
                    }
                    if loinc_overridden {
                        return Err(Error::Invalid(
                            "loinc cannot be changed here: it is derived from the observation.".into(),
                        ));
                    }
                    if group_overridden {
                        return Err(Error::Invalid(
                            "alias_group cannot be changed here: it is derived from the observation.".into(),
                        ));
                    }
                }
                if edited.archive_reexpression
                    && edited.name
                    && !edited.loinc
                    && !edited.alias_group
                    && !edited.bounds
                    && !edited.range
                    && d.alias_group != obs.alias_group
                {
                    obs.ref_low = None;
                    obs.ref_high = None;
                    obs.ref_applies = None;
                    if let Some(b) = obs.ref_basis.as_mut() {
                        b.inactive = true;
                    }
                    obs.method = d.method;
                    obs.loinc = d.loinc;
                    obs.alias_group = d.alias_group;
                    obs.unit_ucum = d.unit_ucum;
                    obs.value_canonical = d.value_canonical;
                    obs.unit_canonical = d.unit_canonical;
                    obs.interpretation = None;
                } else {
                    obs.method = d.method;
                    obs.loinc = d.loinc;
                    obs.alias_group = d.alias_group;
                    obs.unit_ucum = d.unit_ucum;
                    obs.value_canonical = d.value_canonical;
                    obs.unit_canonical = d.unit_canonical;
                    obs.interpretation = d.interpretation;
                }
                // a code the reviewer chose is the row's own: pinned, a later edit of the unit keeps
                // it and the method it names instead of reading the note again (issue 397). A row whose
                // unit the reviewer cleared stays unpinned: the pinned rederive path would judge it on
                // bounds in a unit the row no longer has.
                if edited.loinc
                    && obs.loinc.is_some()
                    && let Some(b) = obs.ref_basis.as_mut()
                    && !b.unit_cleared
                {
                    b.keep_identity = true;
                }
            }
            None => {
                // the row keeps the code it has, as rederive keeps it; recompute canonical fields
                // so a value or unit edit never leaves stale `value_canonical`/`unit_ucum` behind
                derive_canonical_fields(&mut obs, value_unit)?;
                let (interpretation, _) = crate::interpretation(&crate::JudgeIn {
                    value: obs.value_num,
                    comparator: obs.value_cmp.as_deref(),
                    text_code: obs.value_code.as_deref(),
                    printed_value: Some(&obs.printed_value),
                    range: resolved.range(),
                    printed_flag: obs.printed_flag.as_deref(),
                });
                obs.interpretation = stored_flag(interpretation, resolved.basis(), obs.printed_flag.as_deref());
            }
        }
        Ok(obs)
    })
}

/// Recompute the derived layer (loinc, alias group, canonical, interpretation) after a table change.
///
/// Observation rows are immutable, so a changed row is superseded by a copy with the new derived
/// layer and the same source; truth columns never change, except that age/sex-banded `ref_low`,
/// `ref_high`, and `ref_applies` may be re-picked when the profile or date matches a different band
/// of `printed_ref_range`, or another of the ranges a FHIR source sent (never hand-typed bounds), and that
/// cells an earlier re-derivation took out of a urine sediment get that specimen back with their urine test.
/// Only current rows are touched (a provisional row waits for its final report). One `rederive_diff`
/// review item lists what changed, and each touched profile gets a `state.rebuild` job. Returns
/// the changed count. Runs that touch the same profile take turns ([`lock_rederivation`]).
pub async fn rederive(conn: &mut PgConnection, profile_id: Option<Uuid>, since: Option<NaiveDate>) -> Result<i64> {
    rederive_in_order(conn, profile_id.as_ref().map(std::slice::from_ref), since).await
}

/// [`rederive`] for several profiles in one transaction: the locks of all of them come before the
/// first result of any.
pub async fn rederive_profiles(conn: &mut PgConnection, profiles: &[Uuid]) -> Result<i64> {
    rederive_in_order(conn, Some(profiles), None).await
}

/// Take every lock of a re-derivation in the lock order (`lock_set.rs`), then derive the results: the
/// run's own turn, the profiles and documents, the queued archive rows (an accept locks its review item
/// before the observations it writes), and the results last. In a transaction of its own under a bare
/// connection, so the locks hold until the results are stored.
async fn rederive_in_order(
    conn: &mut PgConnection,
    profiles: Option<&[Uuid]>,
    since: Option<NaiveDate>,
) -> Result<i64> {
    let mut tx = sqlx::Connection::begin(conn).await?;
    let targets: BTreeSet<Option<Uuid>> = match profiles {
        Some(ids) => ids.iter().copied().map(Some).collect(),
        None => BTreeSet::from([None]),
    };
    for &target in &targets {
        lock_rederivation(&mut tx, target).await?;
    }
    let held = lock_rederived_documents(&mut tx, profiles).await?;
    for &target in &targets {
        refresh_archive_rows(&mut tx, target).await?;
    }
    let mut changed = 0;
    for &target in &targets {
        changed += rederive_results(&mut tx, target, since, &held).await?;
    }
    tx.commit().await?;
    Ok(changed)
}

/// Derive the current lab results of `profile_id` (every profile when none) again. `locks` are the
/// profiles and documents the run holds.
async fn rederive_results(
    conn: &mut PgConnection,
    profile_id: Option<Uuid>,
    since: Option<NaiveDate>,
    locks: &LockSet,
) -> Result<i64> {
    let version = derivation_version();
    let since = since.and_then(|d| {
        let midnight = d.and_hms_opt(0, 0, 0)?;
        Local
            .from_local_datetime(&midnight)
            .earliest()
            .map(|t| t.with_timezone(&Utc))
    });
    let sql = "select o.*, d.language as doc_lang, d.provider_name, p.household_id as household_id, \
               p.sex_at_birth, p.birth_date, s.kind as src_kind, s.import_ref as src_import_ref \
               from observation o join profile p on p.id = o.profile_id left join src s on s.id = o.src_id \
               left join document d on d.id = o.document_id where o.status = 'current' and o.superseded_at is null \
               and o.category = 'laboratory' and ($1::uuid is null or o.profile_id = $1) \
               and ($2::timestamptz is null or o.effective_at >= $2) \
               order by o.id for update of o";
    // locked by id, as a move or a retraction of a document takes them, then derived in date order
    let mut rows: Vec<RederiveRow> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(since)
        .fetch_all(&mut *conn)
        .await?;
    rows.sort_by_key(|row| (row.o.profile_id, row.o.effective_at, row.o.id));
    // results stored since the profiles and documents were locked, that name one the run does not hold
    let late: HashSet<Uuid> = sqlx::query_scalar(
        "select id from observation where id = any($1) and (profile_id <> all($3) \
           or (document_id is not null and document_id <> all($2))) \
         union select observation_id from observation_link where observation_id = any($1) \
         and document_id is not null and document_id <> all($2)",
    )
    .bind(rows.iter().map(|row| row.o.id).collect::<Vec<_>>())
    .bind(locks.documents().collect::<Vec<_>>())
    .bind(locks.profiles().collect::<Vec<_>>())
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let mut changes: indexmap::IndexMap<Uuid, (Uuid, Vec<Value>)> = indexmap::IndexMap::new();
    // rows whose re-derived value the plausibility check refused: kept, and left for a person. The
    // notice names the row only, never a value: a reader shows the stored value live, under the
    // reader's own scopes, and a server that does not filter the notice has no value to leak (#378)
    let mut held: indexmap::IndexMap<Uuid, (Uuid, Vec<Value>)> = indexmap::IndexMap::new();
    let hold = |held: &mut indexmap::IndexMap<Uuid, (Uuid, Vec<Value>)>, r: &Observation, household_id: Uuid| {
        held.entry(r.profile_id)
            .or_insert_with(|| (household_id, Vec::new()))
            .1
            .push(json!({"old": r.id.to_string(), "reason": "implausible"}));
    };
    // blood counts that may be cells of a urine sediment, and the code of the urine test for those whose history
    // proves it
    let sediment: HashMap<Uuid, bool> = sediment_rows(&mut *conn, profile_id)
        .await?
        .into_iter()
        .map(|(id, _, named)| (id, named))
        .collect();
    let proof: Vec<(Uuid, String)> = sqlx::query_as(SEDIMENT_PROOF)
        .bind(profile_id)
        .fetch_all(&mut *conn)
        .await?;
    let proved: HashMap<Uuid, String> = proof.into_iter().collect();
    // each result under the id it has after the run, with its profile and household, and whether it is to be named
    // although nothing may tell of urine any more: a pinned result can lose a unit that only its row stored
    let mut live: Vec<(Uuid, Uuid, Uuid, bool)> = Vec::with_capacity(rows.len());
    for row in rows {
        let r = &row.o;
        let lang = known_lang(row.doc_lang.as_deref());
        // a structured source's LOINC, UCUM code, and ref bounds are truth: keep them
        let fhir_import = row.src_kind.as_deref() == Some("fhir_import");
        // the value's unit as every writer reads it: the code its source (or its reviewer) gave,
        // else its display (with received FHIR codes read through `units::received_code`)
        let source = value_ucum(
            ValueSource::stored(fhir_import, r, row.src_import_ref.as_deref()),
            ReviewedUnit::Stored,
        );
        // the range is read on the basis the row stores, as its writer read it
        let basis = match r.basis() {
            Some(basis) => basis.clone(),
            None => {
                let received_bounds =
                    fhir_import || (r.supersedes.is_some() && has_fhir_bounds(&mut *conn, r.id).await?);
                legacy_basis(r, received_bounds, lang, source.as_deref())
            }
        };
        // rederive stores the row's own timing again, so it judges on that timing's date; never with
        // a recorded pregnancy, which only a reader's copy is judged by (issue 517)
        let ctx = JudgingContext::new(r.timing(), row.sex_at_birth.as_deref(), row.birth_date);
        // a received range sent beside one for pregnancy is picked again from the resource, as a
        // fresh import picks it now (issue 432)
        let repicked = if fhir_import {
            // an older row is read as its evidence gives it, never as an edit rewrote its `fhir`
            let legacy = legacy_sent(&mut *conn, r)
                .await?
                .map(|fhir| Observation { fhir, ..r.clone() });
            let reviewed = match r.basis() {
                Some(_) => None,
                None => reviewed_range(&mut *conn, r).await?,
            };
            let sent = legacy.as_ref().unwrap_or(r);
            sent_pregnancy_repick(sent, row.src_import_ref.as_deref(), &basis, &ctx, reviewed)?
        } else {
            corrected_sent_repick(&mut *conn, r, &basis, row.sex_at_birth.as_deref(), row.birth_date).await?
        };
        let (ranged, basis) = match repicked {
            Some((ranged, basis)) => (Some(ranged), basis),
            None => (None, basis),
        };
        let ranged = ranged.as_ref().unwrap_or(r);
        let resolved = resolve_stored_range(&RangeInput::stored(ranged, &basis, source.as_deref()), &ctx)?;
        let received = received(&r.accepted_by, row.src_kind.as_deref());
        let suspicious = sediment.get(&r.id);
        live.push((
            r.id,
            r.profile_id,
            row.household_id,
            basis.keep_identity && suspicious == Some(&false),
        ));
        // a count that a re-derivation took out of the urine sediment gets its urine test back
        let urine = proved.get(&r.id).and_then(|code| tables::loinc_codes().get(code));
        // one that may be of urine, without that proof, is left to a person: only its range and flag are read again
        let untouched = suspicious.is_some() && urine.is_none() && !basis.keep_identity;
        let (mut derived, method_derived) = if urine.is_some() || basis.keep_identity || untouched {
            // Reviewer-chosen analyte identity (e.g. archive approval or proposal accept): keep
            // `loinc` and `alias_group` intact and recompute canonical value + interpretation.
            let alias_group = urine.map_or(&r.alias_group, |code| &code.alias_group);
            let unit_ucum =
                UnitInput::from_pair(source.as_deref(), r.printed_unit.as_deref()).and_then(UnitInput::as_ucum);
            let (value_canonical, canonical) = if untouched {
                (r.value_canonical, r.unit_canonical.clone())
            } else {
                let canonical = crate::canonical_unit(alias_group).filter(|unit| !unit.is_empty());
                let value = match (r.value_num, unit_ucum.as_deref(), canonical.as_deref()) {
                    (Some(value), Some(from), Some(to)) => crate::convert(value, from, to, alias_group)?,
                    _ => None,
                };
                (value, canonical)
            };
            let implausible = !untouched && value_canonical.is_some_and(|v| crate::implausible_in(alias_group, v));
            if urine.is_some() && implausible {
                continue; // still a blood count: it is named after the loop
            }
            // a pinned analyte keeps its identity, never an unchecked value (issue 378)
            if basis.keep_identity && implausible && value_canonical != r.value_canonical {
                hold(&mut held, r, row.household_id);
                continue;
            }
            let (interpretation, _) = crate::interpretation(&crate::JudgeIn {
                value: r.value_num,
                comparator: r.value_cmp.as_deref(),
                text_code: r.value_code.as_deref(),
                printed_value: Some(&r.printed_value),
                range: resolved.range(),
                printed_flag: r.printed_flag.as_deref(),
            });
            let mut derived = Derived {
                loinc: r.loinc.clone(),
                alias_group: alias_group.clone(),
                method: r.method.clone(),
                unit_ucum: unit_ucum.or_else(|| fhir_import.then(|| source.clone()).flatten()),
                value_canonical,
                unit_canonical: canonical,
                interpretation: stored_flag(interpretation, resolved.basis(), r.printed_flag.as_deref()),
                specimen: r.specimen.clone(),
            };
            if let Some(code) = urine {
                derived.loinc = Some(code.code.clone());
                derived.method = Some(code.method.clone()).filter(|m| !m.is_empty());
                derived.specimen = Some(code.system.clone());
                // as the next re-derivation reads it: no canonical unit without a canonical value
                derived.unit_canonical = derived.unit_canonical.filter(|_| value_canonical.is_some());
            }
            // the method of the urine test is that of its code, so nothing derived it
            (derived, urine.is_none() && basis.method_derived)
        } else {
            let Some((mut derived, implausible, method_derived)) = derived_layer(
                &mut *conn,
                &LayerIn {
                    printed_name: &r.printed_name,
                    renamed: false,
                    code_given: false,
                    unit: UnitInput::from_pair(source.as_deref(), r.printed_unit.as_deref()),
                    value_num: r.value_num,
                    value_cmp: r.value_cmp.as_deref(),
                    value_code: r.value_code.as_deref(),
                    printed_value: &r.printed_value,
                    printed_flag: r.printed_flag.as_deref(),
                    specimen: r.specimen.as_deref(),
                    method: r.method.as_deref(),
                    method_edited: basis.keep_method,
                    method_derived: basis.method_derived,
                    loinc: r.loinc.as_deref(),
                    received,
                    lang,
                    provider: row.provider_name.as_deref(),
                    household_id: row.household_id,
                    profile_id: r.profile_id,
                },
                &resolved,
            )
            .await?
            else {
                continue; // never lose a code a row already had
            };
            // A value the tables in force call implausible is never published over the stored one
            // (issue 378): a unit read on another scale would replace a sound value with one a
            // thousand times off. The row keeps its stored value until a person reviews it.
            if implausible && derived.value_canonical != r.value_canonical {
                hold(&mut held, r, row.household_id);
                continue;
            }
            if fhir_import && derived.unit_ucum.is_none() {
                derived.unit_ucum = source.clone();
            }
            (derived, method_derived)
        };
        let mut basis_now = resolved.basis().clone();
        basis_now.method_derived = !basis_now.keep_method && method_derived;
        let mut changed = if untouched {
            diff_with_stored_unit(r, &mut derived, &resolved, &basis_now)
        } else {
            diff(r, &derived, &resolved, &basis_now)
        };
        if ranged.printed_ref_range != r.printed_ref_range {
            changed.insert(
                "printed_ref_range".into(),
                json!([r.printed_ref_range, ranged.printed_ref_range]),
            );
        }
        let specimen = if urine.is_some() {
            derived.specimen.clone()
        } else {
            r.specimen.clone()
        };
        if specimen != r.specimen {
            changed.insert("specimen".into(), json!([r.specimen, specimen]));
        }
        if changed.is_empty() {
            continue;
        }
        // Waiting for its document or profile here could deadlock with a move or a deletion, and leaving
        // it out would let the job finish as if it were derived: the run stops, and the job runs again.
        if late.contains(&r.id) {
            return Err(Error::Lifecycle(RESULTS_ARRIVED.into()));
        }
        let new = ObservationIn {
            profile_id: r.profile_id,
            category: r.category.clone(),
            source_kind: r.source_kind.clone(),
            printed_name: r.printed_name.clone(),
            printed_value: r.printed_value.clone(),
            printed_unit: r.printed_unit.clone(),
            printed_ref_range: ranged.printed_ref_range.clone(),
            printed_flag: r.printed_flag.clone(),
            value_num: r.value_num,
            value_cmp: r.value_cmp.clone(),
            value_text: r.value_text.clone(),
            value_code: r.value_code.clone(),
            method: derived.method,
            ref_low: resolved.ref_low(),
            ref_high: resolved.ref_high(),
            ref_applies: resolved.ref_applies(),
            ref_basis: Some(basis_now),
            specimen,
            loinc: derived.loinc,
            alias_group: derived.alias_group,
            unit_ucum: derived.unit_ucum,
            value_canonical: derived.value_canonical,
            unit_canonical: derived.unit_canonical,
            interpretation: derived.interpretation,
            derivation_version: version.clone(),
            effective_at: ctx.timing().at(),
            document_id: r.document_id,
            candidate_row_id: r.candidate_row_id,
            report_key: r.report_key.clone(),
            sensitivity: r.sensitivity.clone(),
            // the resource its source sent; the stored one is built from it and this row
            fhir: if received {
                Some(Received::of_row(r, legacy_sent(&mut *conn, r).await?))
            } else {
                None
            },
        };
        let committed = supersede_observation_with_options(
            &mut *conn,
            r.id,
            &new,
            &SrcRef::Id(r.src_id.clone()),
            &format!("rederive {version}"),
            &CommitOptions {
                reviewed_by: r.reviewed_by,
                ..CommitOptions::new(&r.accepted_by)
            }
            .with_timing(&ctx.timing()),
        )
        .await?;
        if let Some(last) = live.last_mut() {
            last.0 = committed.id;
        }
        changes
            .entry(r.profile_id)
            .or_insert_with(|| (row.household_id, Vec::new()))
            .1
            .push(json!({
                "old": r.id.to_string(),
                "new": committed.id.to_string(),
                "src": r.src_id,
                "changed": Value::Object(changed),
            }));
    }
    // what may still be cells of a urine sediment is named to a person, once, whatever the loop did with it
    let unnamed: HashSet<Uuid> = sediment_rows(&mut *conn, profile_id)
        .await?
        .into_iter()
        .filter_map(|(id, _, named)| (!named).then_some(id))
        .collect();
    for (id, pid, household_id, was_suspicious) in live {
        if was_suspicious || unnamed.contains(&id) {
            held.entry(pid)
                .or_insert_with(|| (household_id, Vec::new()))
                .1
                .push(json!({"old": id.to_string(), "reason": "specimen"}));
        }
    }
    let mut total = 0i64;
    // a profile whose only rows were refused still gets its item: the refusal waits for a person
    for (pid, (household_id, _)) in &held {
        changes.entry(*pid).or_insert_with(|| (*household_id, Vec::new()));
    }
    for (pid, (household_id, items)) in changes {
        total += items.len() as i64;
        let rewrote = !items.is_empty();
        let mut payload = json!({"derivation_version": version, "rows": items});
        if let Some((_, mut kept)) = held.shift_remove(&pid) {
            // a job run again after a crash holds the same rows again: one notice per row and version. A row
            // named for its specimen is listed beside them, and was looked up already
            let noticed: Vec<String> = sqlx::query_scalar(
                "select h->>'old' from review_item ri \
                 cross join lateral jsonb_array_elements( \
                   case when jsonb_typeof(ri.payload->'held') = 'array' then ri.payload->'held' \
                     else '[]'::jsonb end) h \
                 where ri.kind = 'rederive_diff' and ri.profile_id = $1 and ri.payload->>'derivation_version' = $2 \
                   and h->>'reason' = 'implausible' and h->>'old' is not null",
            )
            .bind(pid)
            .bind(&version)
            .fetch_all(&mut *conn)
            .await?;
            kept.retain(|h| h["reason"] != "implausible" || !noticed.iter().any(|n| h["old"] == n.as_str()));
            if !kept.is_empty() {
                payload["held"] = Value::Array(kept);
            }
        }
        if !rewrote && payload.get("held").is_none() {
            continue;
        }
        create_item(
            &mut *conn,
            &ReviewItemIn {
                kind: "rederive_diff".into(),
                household_id: Some(household_id),
                profile_id: Some(pid),
                payload,
                ..Default::default()
            },
        )
        .await?;
        // a rebuild that is already running may have read the rows this replaced (#375)
        let key = format!("state.rebuild:{pid}");
        jobs::enqueue_after_commit(
            &mut *conn,
            "state.rebuild",
            &json!({"profile_id": pid.to_string()}),
            &key,
        )
        .await?;
    }
    Ok(total)
}

/// Whether the unit of a queued card is "per field of the microscope", so that its number is a count of cells there.
fn counted_per_field(card: &ObservationIn) -> bool {
    card.unit_ucum.as_deref() == Some("/[HPF]")
}

/// Derive the open Clinical Archive PDF rows of `profile_id` (every profile when none) again, as
/// rederive derives the saved readings they are compared with. The archive preview compares a
/// queued row by the derived layer in its review payload: left on the old tables, it no longer
/// matches the saved reading it cites once rederive has moved that reading on (#424).
async fn refresh_archive_rows(conn: &mut PgConnection, profile_id: Option<Uuid>) -> Result<()> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "select id from review_item where kind = 'candidate_row' and status = 'open' \
         and payload->'archive_pdf' = 'true'::jsonb and ($1::uuid is null or profile_id = $1) order by id",
    )
    .bind(profile_id)
    .fetch_all(&mut *conn)
    .await?;
    if ids.is_empty() {
        return Ok(());
    }
    let mut set = ownhealth_core::lock_set::LockSet::new();
    for &id in &ids {
        set.review_item(id);
    }
    ownhealth_core::lock_set::lock_rows(&mut *conn, &set).await?;
    // read again under the locks: a row decided meanwhile is no longer queued, so it is left alone
    let items: Vec<(Uuid, Value)> = sqlx::query_as(
        "select id, payload from review_item where id = any($1) and status = 'open' \
         and payload->'archive_pdf' = 'true'::jsonb order by id",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    for (id, payload) in items {
        let obs = ObservationIn::from_json(payload["observation"].clone())?;
        if obs.category != "laboratory" {
            continue;
        }
        let precision = ownhealth_core::review::payload_precision(&payload)?;
        let timing = ownhealth_core::review::payload_timing(&payload, &obs, precision, false);
        let (mut read, mut edited) = (obs.clone(), Edited::default());
        // cells counted per field of urine sediment: only a re-derivation can have given the card a blood count
        let urine = match obs.loinc.as_deref() {
            Some("6690-2") => Some("5821-4"),
            Some("789-8") => Some("13945-1"),
            _ => None,
        };
        if obs.specimen.as_deref() == Some("Urine sed")
            && counted_per_field(&obs)
            && let Some(code) = urine.and_then(|code| tables::loinc_codes().get(code))
        {
            read.loinc = Some(code.code.clone());
            read.alias_group.clone_from(&code.alias_group);
            read.method = Some(code.method.clone()).filter(|m| !m.is_empty());
            edited.keep_identity = true;
        }
        // the row as an approval would store it; a row the judge refuses stays as it was queued
        let mut fresh = match judge(&mut *conn, read, timing, None, &edited).await {
            Ok(fresh) => fresh,
            Err(Error::Invalid(_)) => continue,
            Err(e) => return Err(e),
        };
        // as for a stored result: no canonical unit without a canonical value
        if edited.keep_identity && fresh.value_canonical.is_none() {
            fresh.unit_canonical = None;
        }
        if fresh == obs {
            continue;
        }
        sqlx::query("update review_item set payload = jsonb_set(payload, '{observation}', $2) where id = $1")
            .bind(id)
            .bind(serde_json::to_value(&fresh).map_err(|e| Error::Invalid(e.to_string()))?)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Hold the re-derivation of `profile_id`, or of every profile, until the transaction ends. A second
/// run of the same profile waits here, before it reads a row: one that waited on a row the first run
/// was replacing would find it replaced, and skip the row that took its place, which the first run may
/// have judged on a sex or birth date corrected since. Only re-derivations take this lock, first on
/// their path but for the profile locks a caller holds.
async fn lock_rederivation(conn: &mut PgConnection, profile_id: Option<Uuid>) -> Result<()> {
    let every = match profile_id {
        Some(_) => "select pg_advisory_xact_lock_shared(hashtextextended('normalize.rederive.run', 0))",
        None => "select pg_advisory_xact_lock(hashtextextended('normalize.rederive.run', 0))",
    };
    sqlx::query(every).execute(&mut *conn).await?;
    if let Some(profile_id) = profile_id {
        sqlx::query("select pg_advisory_xact_lock(hashtextextended('normalize.rederive.run:' || $1::uuid::text, 0))")
            .bind(profile_id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// The resource a row stored before migration 1804 (no `source_fhir`) was sent as, from its
/// writer's evidence, on the row or else the nearest row it replaces: the observation of the review
/// item whose accept stored that row, or that row's own `fhir` when a writer committed it unedited
/// (`auto`, `import`: stored as received), or its `source_fhir`. None for a row that has
/// `source_fhir`, and when no evidence holds it: a person's accept or correction may have
/// rewritten `fhir`, so that is never taken as sent.
async fn legacy_sent(conn: &mut PgConnection, r: &Observation) -> Result<Option<Value>> {
    if r.source_fhir.is_some() {
        return Ok(None);
    }
    Ok(sqlx::query_scalar(
        "with recursive chain(id, supersedes, depth) as ( \
           select id, supersedes, 0 from observation where id = $1 \
           union all select o.id, o.supersedes, c.depth + 1 from observation o join chain c on o.id = c.supersedes) \
         select e.sent from chain c join observation o on o.id = c.id \
         cross join lateral (select coalesce(o.source_fhir, \
           (select ri.payload #> '{observation,fhir}' from review_item ri \
             where ri.profile_id = $2 and ri.status = 'accepted' and o.id = any(ri.result_ids) \
               and jsonb_typeof(ri.payload #> '{observation,fhir}') = 'object' \
             order by ri.decided_at desc nulls last limit 1), \
           case when o.accepted_by in ('auto', 'import') then o.fhir end) as sent) e \
         where e.sent is not null order by c.depth limit 1",
    )
    .bind(r.id)
    .bind(r.profile_id)
    .fetch_optional(&mut *conn)
    .await?)
}

/// Job `normalize.rederive`: re-derive one profile's observations, or every profile's, with the
/// tables in force. Rows whose derived layer changed are superseded; the printed layer never changes.
fn rederive_job(ctx: JobContext, job: Job) -> BoxFuture<'static, jobs::HandlerResult> {
    Box::pin(async move {
        let profile_id = match job.payload.get("profile_id") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                v.as_str()
                    .and_then(|s| Uuid::parse_str(s).ok())
                    .ok_or_else(|| JobError::permanent("payload has no valid profile_id"))?,
            ),
        };
        let mut tx = ctx.pool.begin().await?;
        let changed = rederive(&mut tx, profile_id, None).await?;
        tx.commit().await?;
        // the version these rules applied: a start queues a profile again until a worker of this
        // version has run it (`enqueue_outdated`)
        // `archive_rows`: this worker also derives the queued archive PDF rows again (#424), which
        // an older worker of the same version did not
        Ok(Some(
            json!({"changed": changed, "derivation_version": derivation_version(),
                       "archive_rows": "refreshed"}),
        ))
    })
}

/// The `normalize.rederive` jobs that bring stored rows to the tables in force after an upgrade
/// (issue 391): one per profile that has a current lab row derived under another
/// `derivation_version`. A profile is queued once per version: a row a re-derivation leaves
/// unchanged keeps its old version (rows are immutable), and its job, done or still waiting, keeps
/// the next start from queueing that profile again. A profile with open Clinical Archive PDF rows is
/// queued too, until a worker that derives those rows again has run it for this version: an older
/// worker moved the saved readings on and left the queued rows on the old tables, so no saved
/// reading is outdated and only such a job brings the rows back to matching them (#424). A profile
/// whose re-derivation for a corrected sex at birth or birth date ran out of retries is queued again
/// too (issue 531), and so is one whose last attempt a stopped server left running (issue 584). One that
/// loses its last worker while the service runs is queued again by the reaper ([`repair_reaped`]).
/// A profile with a blood count that may be cells of a urine sediment ([`SEDIMENT_ROWS`]) is queued until each such
/// result is repaired or named to a person, whatever version its last job ran.
/// Returns how many jobs it queued.
pub async fn enqueue_outdated(conn: &mut PgConnection) -> Result<u64> {
    let version = derivation_version();
    // Two starts at once: the lock holds the check and the inserts in one transaction, so the second
    // start sees the first one's jobs, whatever state they reached.
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    lock_repairs(&mut tx).await?;
    // A finished job counts only when a worker of this version ran it and says so: an older worker
    // that claimed it applied its own rules.
    let mut profiles: BTreeSet<Uuid> = sqlx::query_scalar(
        "select distinct o.profile_id from observation o \
         where o.status = 'current' and o.superseded_at is null and o.category = 'laboratory' \
         and o.derivation_version <> $1 \
         and not exists (select 1 from job j where j.kind = 'normalize.rederive' \
           and j.dedupe_key = 'normalize.rederive:' || $1 || ':' || o.profile_id::text \
           and (j.state in ('queued', 'running') \
             or (j.state = 'done' and j.result->>'derivation_version' = $1))) \
         union \
         select r.profile_id from review_item r \
         where r.kind = 'candidate_row' and r.status = 'open' and r.payload->'archive_pdf' = 'true'::jsonb \
         and r.profile_id is not null \
         and not exists (select 1 from job j where j.kind = 'normalize.rederive' \
           and j.dedupe_key = 'normalize.rederive:' || $1 || ':' || r.profile_id::text \
           and (j.state in ('queued', 'running') \
             or (j.state = 'done' and j.result->>'derivation_version' = $1 \
               and j.result->>'archive_rows' = 'refreshed')))",
    )
    .bind(&version)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    let sediment = sediment_rows(&mut tx, None).await?;
    profiles.extend(
        sediment
            .into_iter()
            .filter_map(|(_, pid, named)| (!named).then_some(pid)),
    );
    let mut queued = 0;
    for pid in profiles {
        let key = format!("normalize.rederive:{version}:{pid}");
        let payload = json!({"profile_id": pid.to_string()});
        // a plain enqueue, not `enqueue_after_commit`: this transaction writes no row the job reads,
        // and a running job of this version is enough, so no follow-up goes behind it
        if jobs::enqueue(
            &mut tx,
            "normalize.rederive",
            &payload,
            jobs::EnqueueOptions::dedupe(&key),
        )
        .await?
        .is_some()
        {
            queued += 1;
        }
    }
    // A corrected sex at birth or birth date queues its profile's re-derivation. One that ran out of
    // retries left results judged on the old values although their version is current, so the check
    // above never finds them: the profile is queued again, unless a re-derivation that reads the
    // corrected values replaces the lost one (issue 531). One still queued does. One running or done
    // does only when it was created after the lost job ended, or is the repair of that job: an earlier
    // one may have read the profile before the correction was committed. `enqueue_after_commit` gives the job no key when two are
    // already running, and nothing else queues a re-derivation without one. The profile is compared as
    // text: a lost job that names none, or one deleted since, is left out and never fails the start.
    // A job still running on its last attempt counts as lost, under any key: the server that ran it most
    // likely stopped (issue 584). When a worker does still run it, the repair derives the same rows once
    // more. The reaper, which marks it dead when its lease ends, then finds this repair
    // ([`repair_reaped`]).
    let lost: Vec<(Uuid, i64)> = sqlx::query_as(
        "select p.id, max(d.id) from job d join profile p on p.id::text = d.payload->>'profile_id' \
         where d.kind = 'normalize.rederive' \
         and ((d.state = 'running' and d.attempts >= d.max_attempts) or (d.state in ('dead', 'failed') \
           and (d.dedupe_key is null or d.dedupe_key like 'normalize.rederive:identity:%'))) \
         and not exists (select 1 from job j where j.kind = 'normalize.rederive' \
           and (j.state = 'queued' or (j.state in ('running', 'done') \
             and (j.created_at >= d.finished_at \
               or j.dedupe_key = 'normalize.rederive:identity:' || p.id::text || ':repair:' || d.id::text))) \
           and (j.payload->>'profile_id' is null or j.payload->>'profile_id' = d.payload->>'profile_id')) \
         group by 1",
    )
    .fetch_all(&mut *tx)
    .await?;
    for (pid, job) in lost {
        let key = repair_key(pid, job);
        let payload = json!({"profile_id": pid.to_string()});
        if jobs::enqueue(
            &mut tx,
            "normalize.rederive",
            &payload,
            jobs::EnqueueOptions::dedupe(&key),
        )
        .await?
        .is_some()
        {
            queued += 1;
        }
    }
    tx.commit().await?;
    Ok(queued)
}

/// The lock under which a repair is looked for and queued, until the transaction ends: a start and the
/// reaper that see one lost job at the same time queue one repair. Its key names no version, so servers
/// with different rules on one database wait for each other too (issue 630).
async fn lock_repairs(conn: &mut PgConnection) -> sqlx::Result<()> {
    sqlx::query("select pg_advisory_xact_lock(hashtext('normalize.rederive:repair'))")
        .execute(conn)
        .await?;
    Ok(())
}

/// The key of the re-derivation that replaces the lost job `job`. It has the lost job's id: a repair of
/// an earlier one that is still running holds another key. The prefix stays, so a repair that is lost
/// too is found by the next start.
fn repair_key(profile: Uuid, job: i64) -> String {
    format!("normalize.rederive:identity:{profile}{REPAIR}{job}")
}

const REPAIR: &str = ":repair:";

/// The reaper marked `job` dead: its worker died on the last attempt while the service ran, so no start
/// comes to queue the profile again (issue 584). One repair is queued in the same transaction, by the
/// rule of the start ([`enqueue_outdated`]), with two differences. A job that is a repair itself gets
/// none, so a re-derivation that kills every worker ends. A repair of this job that a start queued
/// counts in whatever state it is, so the job never gets a second one.
fn repair_reaped<'c>(conn: &'c mut PgConnection, job: &'c Job) -> BoxFuture<'c, sqlx::Result<()>> {
    Box::pin(async move {
        if job.dedupe_key.as_deref().is_some_and(|key| key.contains(REPAIR)) {
            return Ok(());
        }
        let named = job.payload.get("profile_id").and_then(Value::as_str);
        let Some(pid) = named.and_then(|id| Uuid::parse_str(id).ok()) else {
            return Ok(());
        };
        lock_repairs(&mut *conn).await?;
        let key = repair_key(pid, job.id);
        let needed: bool = sqlx::query_scalar(
            "select exists (select 1 from profile where id = $1) \
             and not exists (select 1 from job j join job d on d.id = $2 where j.kind = 'normalize.rederive' \
               and (j.dedupe_key = $3 \
                 or ((j.state = 'queued' or (j.state in ('running', 'done') and j.created_at >= d.finished_at)) \
                   and (j.payload->>'profile_id' is null or j.payload->>'profile_id' = $1::text))))",
        )
        .bind(pid)
        .bind(job.id)
        .bind(&key)
        .fetch_one(&mut *conn)
        .await?;
        if needed {
            let payload = json!({"profile_id": pid.to_string()});
            jobs::enqueue(conn, "normalize.rederive", &payload, jobs::EnqueueOptions::dedupe(&key)).await?;
        }
        Ok(())
    })
}

/// Register lane A's job handler (`normalize.rederive`) and the judge core runs a row through before
/// it commits it from the review queue. Lane A has no demo hook.
pub fn register() {
    tracing::debug!(lane = LANE, "register");
    jobs::register_handler("normalize.rederive", rederive_job);
    jobs::register_lost_hook("normalize.rederive", repair_reaped);
    register_judge(judge);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(code: &str) -> Value {
        json!({"resourceType": "Observation", "valueQuantity":
            {"value": 5.5, "unit": "mmol/L", "system": "http://unitsofmeasure.org", "code": code}})
    }

    fn stored(resource: &Value, carried: Option<&str>) -> Option<String> {
        let basis = carried.map(|c| RefBasis {
            source: BoundsSource::Received,
            unit: None,
            lang: "en".into(),
            inactive: false,
            unfit: false,
            assumed_not_pregnant: false,
            pregnancy_range_sent: false,
            keep_identity: false,
            carried_ucum: Some(c.into()),
            reexpressed: false,
            unit_cleared: false,
            unit_display_only: false,
            keep_method: false,
            method_derived: false,
        });
        value_ucum(
            ValueSource::new(true, Some(resource), Some("b/Observation/x"), None).with_carried_ucum(basis.as_ref()),
            ReviewedUnit::Stored,
        )
    }

    /// An explicit carried UCUM code (from a reviewer edit) overrides the received code; without a
    /// carried code, the code the received resource sent stays the unit (never inferred from
    /// derived `unit_ucum`).
    #[test]
    fn a_reviewed_code_over_an_unreadable_code_sent_is_the_unit() {
        let r = sent("not a unit");
        assert_eq!(stored(&r, Some("mmol/L")).as_deref(), Some("mmol/L"));
        assert_eq!(stored(&r, None).as_deref(), Some("not a unit"));
    }

    /// Issue 431: a placeholder sent as the code, or carried by a row stored before, is no code, and
    /// a correction carries none.
    #[test]
    fn a_placeholder_sent_or_carried_is_no_code() {
        for code in ["-", "--", "."] {
            assert_eq!(stored(&sent(code), None), None, "{code} sent");
            assert_eq!(stored(&sent(code), Some(code)), None, "{code} carried");
            assert_eq!(carried_ucum_for(Some(code), Some("mmol/L")), None, "{code} corrected");
        }
    }

    #[test]
    fn a_reviewed_unit_over_a_readable_code_sent_is_the_unit() {
        let r = sent("mg/dL");
        assert_eq!(stored(&r, Some("mmol/L")).as_deref(), Some("mmol/L"));
        assert_eq!(stored(&r, None).as_deref(), Some("mg/dL"));
    }

    #[test]
    fn a_row_another_source_wrote_sent_no_code() {
        let r = sent("mg/dL");
        let source = ValueSource::new(false, Some(&r), Some("b/Observation/x"), None);
        assert_eq!(value_ucum(source, ReviewedUnit::Stored), None);
    }

    #[test]
    fn a_unit_edited_on_accept_is_the_reviewers() {
        let r = sent("mg/dL");
        let source = ValueSource::new(true, Some(&r), Some("b/Observation/x"), None);
        let edited = Edited {
            unit: true,
            ucum: Some("mmol/L".into()),
            ..Edited::default()
        };
        assert_eq!(
            value_ucum(source, ReviewedUnit::Edit(&edited)).as_deref(),
            Some("mmol/L")
        );
        let display_only = Edited {
            unit: true,
            ..Edited::default()
        };
        assert_eq!(value_ucum(source, ReviewedUnit::Edit(&display_only)), None);
        assert_eq!(
            value_ucum(source, ReviewedUnit::Edit(&Edited::default())).as_deref(),
            Some("mg/dL")
        );
    }

    fn adult_ctx() -> JudgingContext {
        let at = chrono::DateTime::parse_from_rfc3339("2026-09-14T08:00:00Z").expect("at");
        let birth_adult = chrono::NaiveDate::from_ymd_opt(2000, 1, 1);
        JudgingContext::new(EffectiveTiming::exact(at), Some("female"), birth_adult)
    }

    fn sample_glucose_obs() -> ObservationIn {
        ObservationIn::from_json(json!({
            "profile_id": Uuid::nil(),
            "printed_name": "Glucose",
            "printed_value": "5.1",
            "printed_unit": "mmol/L",
            "unit_ucum": "mmol/L",
            "value_num": "5.1",
            "value_canonical": "92",
            "alias_group": "glucose",
            "derivation_version": "test",
            "effective_at": "2026-09-14T08:00:00+00:00",
        }))
        .expect("obs")
    }

    #[test]
    fn reread_basis_ignores_unused_band_changes() {
        let ctx_adult = adult_ctx();
        // Unused default band `<2.234` changing when unit is cleared must not move the basis when
        // the winning band (`Adultos: <1234`) is unchanged.
        let basis_ul = read_basis(BoundsSource::Printed, Some(UnitInput::Display("/uL")), "es");
        let row_reread = RangeInput::fresh(
            Some("<2.234; Adultos: <1234"),
            Some(Decimal::from(1000)),
            None,
            None,
            &basis_ul,
        );
        let res = resolve_stored_range(&row_reread, &ctx_adult).expect("resolve");
        assert!(res.range().is_none(), "expected unassessed, got {:?}", res.range());
    }

    #[test]
    fn reread_basis_preserves_keep_identity_when_moving_band() {
        // 4944598033: moving a basis via `reread_basis` must keep `keep_identity`.
        let ctx_adult = adult_ctx();
        let mut basis = read_basis(BoundsSource::Printed, Some(UnitInput::Display("/uL")), "es");
        basis.keep_identity = true;
        let row = RangeInput::fresh(Some("2.234 - 5.000"), Some(Decimal::from(3)), None, None, &basis);
        let res = resolve_stored_range(&row, &ctx_adult).expect("resolve");
        assert!(res.basis().unit.is_none(), "basis should move to unitless");
        assert!(
            res.basis().keep_identity,
            "reread_basis must preserve keep_identity when moving the basis"
        );
    }

    #[test]
    fn conflicting_tie_does_not_judge_historically() {
        let ctx_adult = adult_ctx();
        let basis_es = read_basis(BoundsSource::Printed, None, "es");
        let applies = json!({"sex": "female"});
        let row_tie = RangeInput {
            printed_ref_range: Some("Mujeres: <1/80; Adultos: <1/160"),
            ref_low: None,
            ref_high: None,
            ref_applies: Some(&applies),
            basis: &basis_es,
            numeric_value: false,
            unit: None,
            fresh: false,
        };
        let res_tie = resolve_stored_range(&row_tie, &ctx_adult).expect("resolve tie");
        assert!(res_tie.range().is_none(), "tie must not judge historically");
    }

    #[test]
    fn inactive_basis_never_judges() {
        let ctx_adult = adult_ctx();
        let mut inactive = read_basis(BoundsSource::Printed, Some(UnitInput::Display("mg/dL")), "en");
        inactive.inactive = true;
        let row_inactive = RangeInput::fresh(
            Some("70 - 100"),
            Some(Decimal::from(120)),
            Some("mg/dL"),
            Some("mg/dL"),
            &inactive,
        );
        let res_inactive = resolve_stored_range(&row_inactive, &ctx_adult).expect("inactive");
        assert!(res_inactive.range().is_none());
    }

    #[test]
    fn derive_canonical_fields_recomputes_canonical_and_skips_unreadable_unit() {
        let mut obs = sample_glucose_obs();
        derive_canonical_fields(&mut obs, Some("mmol/L".into())).expect("canonical");
        assert_eq!(
            obs.value_canonical,
            crate::convert(Decimal::new(51, 1), "mmol/L", "mg/dL", "glucose").expect("conv")
        );
        // O3: unreadable display text must never be written into `unit_ucum`.
        let mut unreadable = sample_glucose_obs();
        unreadable.printed_unit = Some("unreadable-unit-xyz".into());
        derive_canonical_fields(&mut unreadable, Some("unreadable-unit-xyz".into())).expect("unreadable");
        assert_eq!(unreadable.unit_ucum, None);
    }

    #[test]
    fn read_basis_respects_unit_input_origin() {
        // M1 + 4944598007: Display `m/uL` reads as synonym `10*6/uL`; Ucum `m/uL` stays `m/uL`.
        assert_eq!(
            read_basis(BoundsSource::Printed, Some(UnitInput::Display("m/uL")), "en")
                .unit
                .as_deref(),
            Some("10*6/uL")
        );
        assert_eq!(
            read_basis(BoundsSource::Received, Some(UnitInput::Ucum("m/uL")), "en")
                .unit
                .as_deref(),
            Some("m/uL")
        );
        assert_eq!(
            read_basis(BoundsSource::Printed, UnitInput::from_stored(Some("m/uL")), "en")
                .unit
                .as_deref(),
            Some("m/uL")
        );
    }

    #[test]
    fn original_fhir_value_unit_ignores_edited_printed_unit_when_source_omits_unit() {
        // 4898313859: `original_fhir_value_unit` must not fall back to a reviewer-edited
        // `printed_unit` when the sent FHIR valueQuantity carried no unit/code.
        let mut unitless_fhir = sample_glucose_obs();
        unitless_fhir.printed_unit = Some("mg/dL".into());
        unitless_fhir.fhir = Some(Received::new(json!({
            "resourceType": "Observation",
            "valueQuantity": {"value": 5.1}
        })));
        assert_eq!(
            original_fhir_value_unit(
                &unitless_fhir,
                Some(ValuePart::of_import_ref(Some("fhir:Observation/obs-1")))
            ),
            None
        );
    }

    #[test]
    fn kept_sent_unit_distinguishes_unknown_legacy_from_known_unitless() {
        // 4898313859: `kept_sent_unit` distinguishes an unknown legacy unit from a known unitless
        // analyte (INR/pH) or explicitly unitless range.
        let kept_low = ownhealth_core::observations::KeptBound {
            high: false,
            value: Decimal::from(70),
            unit: None,
        };
        let legacy_no_unit = [crate::SentRange {
            low: Some(Decimal::from(70)),
            high: Some(Decimal::from(100)),
            ..crate::SentRange::default()
        }];
        assert_eq!(
            kept_sent_unit(&legacy_no_unit, &kept_low, None, false),
            KeptUnit::Unknown
        );
        assert_eq!(
            kept_sent_unit(&legacy_no_unit, &kept_low, None, true),
            KeptUnit::Known(None)
        );
        let explicit_unitless = [crate::SentRange {
            low: Some(Decimal::from(70)),
            high: Some(Decimal::from(100)),
            unitless_bounds: true,
            ..crate::SentRange::default()
        }];
        assert_eq!(
            kept_sent_unit(&explicit_unitless, &kept_low, None, false),
            KeptUnit::Known(None)
        );
    }

    #[test]
    fn validate_typed_bounds_accepts_unit_tail_and_rejects_mismatch() {
        // Opus m5 + Round 8 item 4: vital-sign range text with a unit tail validates only when the
        // tail is on the same scale as the value's unit; cross-scale tails (e.g. mg/dL on mmol/L)
        // and mismatched bounds are rejected.
        assert!(
            validate_typed_bounds(
                Some("100 - 130 mmHg"),
                Some(Decimal::from(100)),
                Some(Decimal::from(130)),
                Some("mm[Hg]"),
            )
            .is_ok()
        );
        assert!(
            validate_typed_bounds(
                Some("100 - 130 mmHg"),
                Some(Decimal::from(90)),
                Some(Decimal::from(120)),
                Some("mm[Hg]"),
            )
            .is_err()
        );
        assert!(
            validate_typed_bounds(
                Some("70 - 110 mg/dL"),
                Some(Decimal::from(70)),
                Some(Decimal::from(110)),
                Some("mmol/L"),
            )
            .is_err(),
            "cross-scale unit tail mg/dL on mmol/L value must be refused"
        );
        assert!(
            validate_typed_bounds(
                Some("70 - 100 mmol/L"),
                Some(Decimal::from(70)),
                Some(Decimal::from(100)),
                Some("mg/dL"),
            )
            .is_err(),
            "cross-scale unit tail mmol/L on mg/dL value must be refused"
        );
        assert!(
            validate_typed_bounds(
                Some("1,200 - 2,200 mg/dL"),
                Some(Decimal::new(12, 1)),
                Some(Decimal::new(22, 1)),
                Some("mg/dL"),
            )
            .is_ok(),
            "comma decimal with same-scale unit tail matches typed 1.2 - 2.2"
        );
        assert!(
            validate_typed_bounds(
                Some("1,200 - 2,200 mg/dL"),
                Some(Decimal::from(1200)),
                Some(Decimal::from(2200)),
                Some("mg/dL"),
            )
            .is_ok(),
            "thousands-comma reading 1200 - 2200 must be accepted for 1,200 - 2,200 mg/dL"
        );
        assert!(
            validate_typed_bounds(
                Some("1,200 - 2,200 mg/dL"),
                Some(Decimal::from(5)),
                Some(Decimal::from(9)),
                Some("mg/dL"),
            )
            .is_err(),
            "typed 5 - 9 disagrees with both readings of 1,200 - 2,200 mg/dL"
        );
    }

    #[test]
    fn decide_typed_basis_never_falls_back_to_parse_range() {
        // Round 9 item F: for BoundsSource::Typed, decide must not fall back to the report parser
        // `parse_range` when typed text fails `parse_typed_bounds_candidates` (e.g. multi-band
        // report text or a conflicting unit tail).
        let basis = read_basis(BoundsSource::Typed, Some(UnitInput::Display("mg/dL")), "en");
        let row = RangeInput::fresh(
            Some("Male: 70 - 110; Female: 60 - 100"),
            Some(Decimal::from(90)),
            None,
            Some("mg/dL"),
            &basis,
        );
        let (outcome, check) = decide(&row, &adult_ctx()).expect("decide");
        assert!(
            matches!(outcome, RangeOutcome::None),
            "Typed basis must not fall back to parse_range; got {outcome:?}"
        );
        assert!(
            check
                .as_ref()
                .is_some_and(|c| !c.ok && c.reason.as_deref() == Some("range_parse")),
            "expected range_parse failure check, got {check:?}"
        );
    }

    #[test]
    fn parse_typed_bounds_candidates_does_not_treat_leading_zero_as_thousands() {
        // Round 10 m2: Spanish "0,350 - 4,940" must only read as 0.35 - 4.94, never 350 - 4940.
        let candidates = parse_typed_bounds_candidates("0,350 - 4,940", Some("mIU/L"));
        assert_eq!(
            candidates.len(),
            1,
            "0,350 - 4,940 must not produce a thousands-comma candidate: {candidates:?}"
        );
        assert_eq!(candidates[0].low, Some(Decimal::new(350, 3)));
        assert_eq!(candidates[0].high, Some(Decimal::new(4940, 3)));
        assert!(
            validate_typed_bounds(
                Some("0,350 - 4,940"),
                Some(Decimal::from(350)),
                Some(Decimal::from(4940)),
                Some("mIU/L"),
            )
            .is_err(),
            "350 - 4940 must be rejected for 0,350 - 4,940"
        );
    }

    #[test]
    fn decide_typed_basis_mismatched_stored_bounds_warns_instead_of_picking_first() {
        // Round 10 m3: when a typed basis has stored bounds that match no parsed candidate,
        // decide emits a range_bounds_mismatch warning instead of silently picking the first reading.
        let basis = read_basis(BoundsSource::Typed, Some(UnitInput::Display("mg/dL")), "en");
        let row = RangeInput {
            printed_ref_range: Some("70 - 100"),
            ref_low: Some(Decimal::from(50)),
            ref_high: Some(Decimal::from(80)),
            ref_applies: None,
            numeric_value: true,
            unit: Some("mg/dL".into()),
            basis: &basis,
            fresh: false,
        };
        let (outcome, check) = decide(&row, &adult_ctx()).expect("decide");
        assert!(
            check
                .as_ref()
                .is_some_and(|c| !c.ok && c.reason.as_deref() == Some("range_bounds_mismatch")),
            "expected range_bounds_mismatch warning check, got {check:?}"
        );
        assert!(
            matches!(
                outcome,
                RangeOutcome::KeptStored(ref r)
                    if r.low == Some(Decimal::from(50)) && r.high == Some(Decimal::from(80))
            ),
            "expected KeptStored(50..80), got {outcome:?}"
        );
    }

    #[test]
    fn validate_typed_bounds_rejects_malformed_decimal_and_comma_mix() {
        // CR 4964162904: `1.2,000 - 2.2,000` must never strip `,000` to `1.2 - 2.2`.
        let candidates = parse_typed_bounds_candidates("1.2,000 - 2.2,000", Some("mg/dL"));
        assert!(
            candidates.is_empty(),
            "malformed 1.2,000 - 2.2,000 must produce no candidates: {candidates:?}"
        );
        assert!(
            validate_typed_bounds(
                Some("1.2,000 - 2.2,000"),
                Some(Decimal::new(12, 1)),
                Some(Decimal::new(22, 1)),
                Some("mg/dL"),
            )
            .is_err(),
            "malformed 1.2,000 - 2.2,000 must be rejected"
        );
    }

    #[test]
    fn validate_typed_bounds_accepts_multi_comma_thousands_without_unit_suffix() {
        // CR 4964162923: `1,200,000 - 2,200,000` without a unit suffix must be accepted,
        // while a mismatched unit suffix is still rejected.
        assert!(
            validate_typed_bounds(
                Some("1,200,000 - 2,200,000"),
                Some(Decimal::from(1_200_000)),
                Some(Decimal::from(2_200_000)),
                Some("/uL"),
            )
            .is_ok(),
            "1,200,000 - 2,200,000 without unit suffix must be accepted"
        );
        assert!(
            validate_typed_bounds(
                Some("1,200,000 - 2,200,000 mmol/L"),
                Some(Decimal::from(1_200_000)),
                Some(Decimal::from(2_200_000)),
                Some("mg/dL"),
            )
            .is_err(),
            "mismatched unit suffix on multi-comma thousands must still be rejected"
        );
    }

    #[test]
    fn decide_typed_bounds_mismatch_keeps_stored_bound_and_exclusive_operator() {
        // CR 4978580712: stored upper bound 110 with typed text `< 100` keeps 110, emits
        // `range_bounds_mismatch`, and preserves `high_inclusive == false` from `< 100`.
        let basis = RefBasis {
            source: BoundsSource::Typed,
            unit: Some("mg/dL".into()),
            lang: "en".into(),
            inactive: false,
            unfit: false,
            assumed_not_pregnant: false,
            pregnancy_range_sent: false,
            keep_identity: false,
            carried_ucum: None,
            reexpressed: false,
            unit_cleared: false,
            unit_display_only: false,
            keep_method: false,
            method_derived: false,
        };
        let row = RangeInput {
            printed_ref_range: Some("< 100"),
            ref_low: None,
            ref_high: Some(Decimal::from(110)),
            ref_applies: None,
            numeric_value: true,
            unit: Some("mg/dL".into()),
            basis: &basis,
            fresh: false,
        };
        let (outcome, check) = decide(&row, &adult_ctx()).expect("decide");
        assert_eq!(
            check.as_ref().and_then(|c| c.reason.as_deref()),
            Some("range_bounds_mismatch")
        );
        assert!(
            matches!(
                outcome,
                RangeOutcome::KeptStored(ref r)
                    if r.low.is_none() && r.high == Some(Decimal::from(110)) && !r.high_inclusive
            ),
            "expected KeptStored(< 110, exclusive), got {outcome:?}"
        );
    }

    #[test]
    fn non_lab_partial_bound_edit_rejects_cross_scale_kept_endpoint() {
        // CR 4980923980: a queued vital-sign result of 90 mg/dL with received bounds 3.9-5.6 mmol/L
        // edited on ref_low only must reject the retained 5.6 mmol/L endpoint, while accepting
        // same-scale partial edits and edits that explicitly supply both endpoints.
        let mut obs: ObservationIn = serde_json::from_value(serde_json::json!({
            "profile_id": Uuid::nil(),
            "category": "vital-signs",
            "source_kind": "clinical",
            "printed_name": "Glucose",
            "printed_value": "90",
            "printed_unit": "mg/dL",
            "printed_ref_range": "1 - 5.6",
            "value_num": "90",
            "ref_low": "1",
            "ref_high": "5.6",
            "alias_group": "glucose",
            "derivation_version": "test",
            "effective_at": "2026-06-01T08:00:00Z",
        }))
        .expect("obs");
        obs.fhir = Some(Received::new(serde_json::json!({
            "resourceType": "Observation",
            "status": "final",
            "valueQuantity": {"value": 90, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"},
            "referenceRange": [{
                "low": {"value": 3.9, "unit": "mmol/L", "system": "http://unitsofmeasure.org", "code": "mmol/L"},
                "high": {"value": 5.6, "unit": "mmol/L", "system": "http://unitsofmeasure.org", "code": "mmol/L"},
            }],
        })));
        let part = Some(ValuePart::of_import_ref(Some("b/Observation/x")));
        let cross_scale_edit = Edited {
            bounds: true,
            kept_bound: Some(ownhealth_core::observations::KeptBound {
                unit: Some(Some("mmol/L".into())),
                high: true,
                value: Decimal::new(56, 1),
            }),
            ..Edited::default()
        };
        let err = judge_non_lab(obs.clone(), part, &cross_scale_edit)
            .expect_err("cross-scale retained bound on non-lab row must be rejected");
        assert!(matches!(err, Error::Invalid(_)), "expected Error::Invalid, got {err:?}");

        let same_scale_edit = Edited {
            bounds: true,
            kept_bound: Some(ownhealth_core::observations::KeptBound {
                unit: Some(Some("mg/dL".into())),
                high: true,
                value: Decimal::new(100, 0),
            }),
            ..Edited::default()
        };
        let mut same_scale_obs = obs.clone();
        same_scale_obs.printed_ref_range = Some("65 - 100".into());
        same_scale_obs.ref_low = Some(Decimal::from(65));
        same_scale_obs.ref_high = Some(Decimal::from(100));
        assert!(judge_non_lab(same_scale_obs, part, &same_scale_edit).is_ok());

        let both_supplied_edit = Edited {
            bounds: true,
            kept_bound: None,
            ..Edited::default()
        };
        assert!(judge_non_lab(obs, part, &both_supplied_edit).is_ok());
    }

    /// Every writer that commits a queued or proposed row through core has it judged here, with or
    /// without a reviewer's edits (issue 593).
    #[test]
    fn a_non_lab_row_queued_with_a_placeholder_code_is_judged_without_one() {
        let queued = |code: &str| -> ObservationIn {
            serde_json::from_value(serde_json::json!({
                "profile_id": Uuid::nil(), "category": "vital-signs", "source_kind": "clinical",
                "printed_name": "Synthetic weight", "printed_value": "70", "value_num": "70",
                "printed_unit": "kg", "unit_ucum": code, "alias_group": "synthetic_593",
                "derivation_version": "test", "effective_at": "2026-06-01T08:00:00Z",
            }))
            .expect("obs")
        };
        for code in ["-", "--", "."] {
            let judged = judge_non_lab(queued(code), None, &Edited::default()).expect("judged");
            assert_eq!(
                (judged.unit_ucum, judged.printed_unit.as_deref()),
                (None, Some("kg")),
                "{code}"
            );
        }
        let judged = judge_non_lab(queued("kg"), None, &Edited::default()).expect("judged");
        assert_eq!(judged.unit_ucum.as_deref(), Some("kg"));
    }
}
