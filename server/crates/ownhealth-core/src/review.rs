//! Review queue: candidate rows, agent proposals and anything else a person must confirm
//! (`core/review.py`).
//!
//! Importers call `submit_candidate` (document rows) or `route_fact` (structured imports). Both
//! apply the auto-accept rule; a row that passes is committed with accepted_by='auto', anything
//! else becomes an open review item with its reason codes and check results. Nothing is dropped.
//!
//! A person then accepts (optionally with edits), rejects with a reason, reopens, or bulk-accepts
//! the rows of one document that passed every check. Kinds other than candidate rows register an
//! accept handler with `register_accept_handler` (lane F for agent proposals, lane C for FHIR, ...).

use std::collections::{BTreeSet, HashMap};
use std::sync::{LazyLock, RwLock};

use crate::review_locks::{self, Decision, DocumentState, LockedDecision};
use chrono::{DateTime, NaiveDate, Utc};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use crate::acceptance::{Check, DEFAULT_THRESHOLD, auto_accept, failed_reasons};
use crate::blobs::BlobStore;
use crate::error::{Error, Result};
use crate::fhir::versions::{Kept, ResourceIdentity, Version, lock_versions, received_identity, reviewed_version};
use crate::observations::{
    CommitOptions, EffectivePrecision, EffectiveTiming, ObservationIn, commit_observation, get_observation,
    only_derived_again, supersede_observation_with_options,
};
use crate::provenance::{SrcIn, SrcRef, region_label};
use crate::pyjson::row;

pub const REVIEW_KINDS: [&str; 21] = [
    "candidate_row",
    "agent_proposal",
    "fhir_unmapped",
    "document_identity",
    "amended_report",
    "rederive_diff",
    "genome_reinterpretation",
    "job_failed",
    "restore_check_failed",
    "pending_document",
    "near_duplicate",
    "encrypted_document",
    "source_gap",
    "fhir_unmapped_summary",
    "family_proposal",
    "imaging_study",
    MCP_CHANGE_KIND,
    crate::family::intake::LINK,
    crate::family::intake::CHANGE,
    crate::family::intake::CONFLICT,
    crate::family::intake::ADOPT,
];

/// Edits correct what was read; they never move a fact to another profile, household, document or
/// source. The result is always written where the item is (document_identity names its target and
/// is checked by the route).
pub const FIXED_EDIT_KEYS: [&str; 5] = ["document_id", "household_id", "profile_id", "src", "src_id"];

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ReviewItemIn {
    pub kind: String,
    pub household_id: Option<Uuid>,
    pub profile_id: Option<Uuid>,
    pub payload: Value,
    pub reasons: Vec<String>,
    pub document_id: Option<Uuid>,
    pub candidate_row_id: Option<Uuid>,
    pub observation_id: Option<Uuid>,
    pub ref_table: Option<String>,
    pub ref_id: Option<Uuid>,
    pub row_conf: Option<f64>,
    pub proposed_by_token: Option<Uuid>,
    pub context_documents: Option<Vec<Uuid>>,
    pub context_src_ids: Option<Vec<String>>,
}

/// A review_item row. `Serialize` gives what FastAPI sent for the row dict.
#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow)]
pub struct ReviewItem {
    pub id: Uuid,
    pub household_id: Option<Uuid>,
    pub profile_id: Option<Uuid>,
    pub kind: String,
    pub reasons: Vec<String>,
    pub document_id: Option<Uuid>,
    pub candidate_row_id: Option<Uuid>,
    pub observation_id: Option<Uuid>,
    pub ref_table: Option<String>,
    pub ref_id: Option<Uuid>,
    pub payload: Value,
    #[serde(serialize_with = "row::opt_f32")]
    pub row_conf: Option<f32>,
    pub proposed_by_token: Option<Uuid>,
    /// The documents and src ids the proposing agent read ([`crate::cycle_reach`]): never serialized
    /// with the item, since a reader sees only the ones [`crate::cycle_reach::review_item`] keeps.
    #[serde(skip_serializing)]
    pub context_documents: Option<Vec<Uuid>>,
    #[serde(skip_serializing)]
    pub context_src_ids: Option<Vec<String>>,
    pub status: String,
    pub decided_by: Option<Uuid>,
    #[serde(serialize_with = "row::opt_ts")]
    pub decided_at: Option<DateTime<Utc>>,
    pub decision_reason: Option<String>,
    pub result_ids: Option<Vec<Uuid>>,
    #[serde(serialize_with = "row::ts")]
    pub created_at: DateTime<Utc>,
}

/// One row an extractor read from a page, already normalized into an `ObservationIn`.
#[derive(Debug, Clone, PartialEq)]
pub struct CandidateIn {
    pub page_no: i32,
    pub bbox: [f64; 4],
    /// name, value, unit, ref_range, flag: {text, bbox, conf}
    pub cells: Value,
    pub row_conf: f64,
    pub observation: ObservationIn,
    /// How much of `observation.effective_at` the source stated. Required, so no importer can drop it.
    pub effective_precision: EffectivePrecision,
    pub checks: Vec<Check>,
}

/// The payload key that carries a queued fact's [`EffectivePrecision`] to its acceptance.
pub const PRECISION_KEY: &str = "effective_precision";

/// Record a queued fact's precision in its review payload. Unspecified is left out: items queued
/// before the precision was carried have no key and read back as unspecified.
pub fn put_precision(payload: &mut Map<String, Value>, precision: EffectivePrecision) {
    if precision != EffectivePrecision::Unspecified {
        payload.insert(PRECISION_KEY.into(), json!(precision.as_str()));
    }
}

/// The precision a review payload recorded with [`put_precision`].
pub fn payload_precision(payload: &Value) -> Result<EffectivePrecision> {
    match payload.get(PRECISION_KEY) {
        None | Some(Value::Null) => Ok(EffectivePrecision::Unspecified),
        Some(v) => v
            .as_str()
            .and_then(EffectivePrecision::parse)
            .ok_or_else(|| Error::Invalid(format!("{PRECISION_KEY}: unknown value {v}"))),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RouteResult {
    /// `auto_accepted` | `in_review`
    pub state: &'static str,
    pub observation_id: Option<Uuid>,
    pub src_id: Option<String>,
    pub review_item_id: Option<Uuid>,
    pub reasons: Vec<String>,
}

/// `fn(conn, item, user_id, edits) -> created row ids` for one review kind.
pub type AcceptHandler =
    for<'c> fn(&'c mut PgConnection, &'c ReviewItem, Uuid, Option<&'c Value>) -> BoxFuture<'c, Result<Vec<Uuid>>>;

static ACCEPT_HANDLERS: LazyLock<RwLock<HashMap<String, AcceptHandler>>> = LazyLock::new(|| {
    let mut m: HashMap<String, AcceptHandler> = HashMap::new();
    m.insert("candidate_row".into(), accept_candidate_boxed);
    m.insert(crate::gedcom::KIND.into(), crate::gedcom::accept_proposal_boxed);
    m.insert(crate::family::intake::LINK.into(), crate::family::intake::accept_boxed);
    m.insert(
        crate::family::intake::CHANGE.into(),
        crate::family::intake::accept_boxed,
    );
    m.insert(
        crate::family::intake::CONFLICT.into(),
        crate::family::intake::accept_conflict_boxed,
    );
    m.insert(
        crate::family::intake::ADOPT.into(),
        crate::family::intake::accept_adopt_boxed,
    );
    RwLock::new(m)
});

/// An [`AcceptHandler`] that also gets the blob store, for a kind whose accept moves files to another
/// profile's key (`document_identity`): [`accept_with`] runs it, [`accept`] refuses it.
/// The handler gets the move's locks, which the decision took before the review item, and whether
/// the caller holds Cycle authority (`CYCLE_DATA`) on the source profile: it moves the document
/// under them and takes no lock of a lower step after the item.
pub type MovingAcceptHandler = for<'c> fn(
    &'c mut PgConnection,
    &'c BlobStore,
    &'c ReviewItem,
    Option<&'c DocumentState>,
    Uuid,
    Option<&'c Value>,
    bool,
) -> BoxFuture<'c, Result<Vec<Uuid>>>;

static MOVING_HANDLERS: LazyLock<RwLock<HashMap<String, MovingAcceptHandler>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Register the accept handler of a kind whose accept moves files (see [`MovingAcceptHandler`]).
pub fn register_moving_accept_handler(kind: &str, handler: MovingAcceptHandler) {
    if let Ok(mut m) = MOVING_HANDLERS.write() {
        m.insert(kind.to_string(), handler);
    }
}

/// Register the accept handler of one review kind (lanes call this from their `register()`).
pub fn register_accept_handler(kind: &str, handler: AcceptHandler) {
    if let Ok(mut m) = ACCEPT_HANDLERS.write() {
        m.insert(kind.to_string(), handler);
    }
}

fn accept_handler(kind: &str) -> Option<AcceptHandler> {
    ACCEPT_HANDLERS.read().ok().and_then(|m| m.get(kind).copied())
}

// ------------------------------------------------------------- extraction runs ----

/// The run starts at the moment of this call, not at the start of the transaction. An import makes it while it holds its
/// document, so the runs of a document start in the order in which they read it.
pub async fn create_extraction_run(
    conn: &mut PgConnection,
    document_id: Uuid,
    extractor: &str,
    extractor_version: &str,
    config_hash: &[u8],
    engine: Option<&str>,
    engine_version: Option<&str>,
) -> Result<Uuid> {
    Ok(sqlx::query_scalar(
        "insert into extraction_run (document_id, engine, engine_version, extractor, extractor_version, config_hash, \
         started_at) values ($1, $2, $3, $4, $5, $6, clock_timestamp()) returning id",
    )
    .bind(document_id)
    .bind(engine)
    .bind(engine_version)
    .bind(extractor)
    .bind(extractor_version)
    .bind(config_hash)
    .fetch_one(conn)
    .await?)
}

/// `status`: done | failed.
pub async fn finish_extraction_run(
    conn: &mut PgConnection,
    run_id: Uuid,
    status: &str,
    error: Option<&str>,
) -> Result<()> {
    sqlx::query("update extraction_run set status = $1, error = $2, finished_at = clock_timestamp() where id = $3")
        .bind(status)
        .bind(error)
        .bind(run_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Notes on the run an import made which job ran it: the counts of that job leave out the changed values of its own
/// runs only. An import that made no run has nothing to note.
///
/// A job handler calls this last in the transaction that stores its import, with or without a run, and in any earlier
/// transaction of the job that writes about the document. It fails unless
/// `worker` still holds the job, as `jobs::complete` asks, so an import whose job went to another worker is rolled back
/// and not stored beside that worker's. The job row stays locked until the commit: nobody else can take the job before
/// this run is stored, so the newest run of a job is that of the worker that held it last.
///
/// The lock never waits. The import holds its document here, and the lock order wants no wait for a job row after it.
/// A job row that the reaper locked `for update` has an expired lease and is lost. The worker's own heartbeat takes a
/// weaker lock, which `for key share` lets through.
pub async fn record_run_job(conn: &mut PgConnection, run_id: Option<Uuid>, job: i64, worker: &str) -> Result<()> {
    let held: Option<i64> = sqlx::query_scalar(
        "select id from job where id = $1 and locked_by = $2 and state = 'running' for key share skip locked",
    )
    .bind(job)
    .bind(worker)
    .fetch_optional(&mut *conn)
    .await?;
    if held.is_none() {
        return Err(Error::Lifecycle(
            "this worker no longer holds the job, so its import is not stored".into(),
        ));
    }
    if let Some(run_id) = run_id {
        sqlx::query("update extraction_run set job_id = $2 where id = $1")
            .bind(run_id)
            .bind(job)
            .execute(conn)
            .await?;
    }
    Ok(())
}

// -------------------------------------------------------------------- routing ----

pub async fn create_item(conn: &mut PgConnection, item: &ReviewItemIn) -> Result<Uuid> {
    if !REVIEW_KINDS.contains(&item.kind.as_str()) {
        return Err(Error::Invalid(format!("kind: unknown value {:?}", item.kind)));
    }
    Ok(sqlx::query_scalar(
        "insert into review_item (kind, household_id, profile_id, payload, reasons, document_id, candidate_row_id, \
         observation_id, ref_table, ref_id, row_conf, proposed_by_token, context_documents, context_src_ids) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) returning id",
    )
    .bind(&item.kind)
    .bind(item.household_id)
    .bind(item.profile_id)
    .bind(&item.payload)
    .bind(&item.reasons)
    .bind(item.document_id)
    .bind(item.candidate_row_id)
    .bind(item.observation_id)
    .bind(&item.ref_table)
    .bind(item.ref_id)
    .bind(item.row_conf.map(|c| c as f32))
    .bind(item.proposed_by_token)
    .bind(&item.context_documents)
    .bind(&item.context_src_ids)
    .fetch_one(conn)
    .await?)
}

async fn household_of_profile(conn: &mut PgConnection, profile_id: Uuid) -> Result<Uuid> {
    Ok(sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(profile_id)
        .fetch_one(conn)
        .await?)
}

/// What `route_fact` needs about one fact.
pub struct RouteFact<'a> {
    pub observation: &'a ObservationIn,
    /// How much of `observation.effective_at` the source stated: committed with the fact, or kept in
    /// the review payload until a person accepts it.
    pub effective_precision: EffectivePrecision,
    pub src: &'a SrcIn,
    pub checks: &'a [Check],
    pub row_conf: f64,
    /// A `SOURCE_ALLOWANCES` value.
    pub allowance: &'a str,
    /// matched | hinted | mismatch | missing
    pub identity: &'a str,
    pub threshold: f64,
    pub provisional: bool,
    pub candidate_row_id: Option<Uuid>,
    /// Merged into the review payload.
    pub extra_payload: Option<Map<String, Value>>,
    /// How the source dated the fact; it is committed, now or on accept, with exactly this. None
    /// stores the observation's instant with the unspecified precision (the UTC date).
    pub timing: Option<EffectiveTiming>,
}

impl<'a> RouteFact<'a> {
    pub fn new(
        observation: &'a ObservationIn,
        effective_precision: EffectivePrecision,
        src: &'a SrcIn,
        checks: &'a [Check],
        row_conf: f64,
        allowance: &'a str,
        identity: &'a str,
    ) -> Self {
        RouteFact {
            observation,
            effective_precision,
            src,
            checks,
            row_conf,
            allowance,
            identity,
            threshold: DEFAULT_THRESHOLD,
            provisional: false,
            candidate_row_id: None,
            extra_payload: None,
            timing: None,
        }
    }

    /// The timing the fact is committed with: `timing` when the source gave one, else the
    /// observation's instant at `effective_precision`.
    fn timing(&self) -> EffectiveTiming {
        self.timing
            .unwrap_or_else(|| EffectiveTiming::new(self.observation.effective_at, self.effective_precision))
    }
}

/// The review payload key that carries a date-only fact's calendar date to its accept, beside
/// [`PRECISION_KEY`].
const DATE_KEY: &str = "effective_date";

/// The timing an accepted candidate is committed with: the one it was routed with, unless the
/// reviewer edited the instant, which keeps the precision and dates the row by the new instant.
pub fn payload_timing(
    payload: &Value,
    obs: &ObservationIn,
    precision: EffectivePrecision,
    instant_edited: bool,
) -> EffectiveTiming {
    timing_at(payload, obs.effective_at, precision, instant_edited)
}

fn timing_at(
    payload: &Value,
    at: chrono::DateTime<chrono::FixedOffset>,
    precision: EffectivePrecision,
    instant_edited: bool,
) -> EffectiveTiming {
    let date = payload
        .get(DATE_KEY)
        .and_then(Value::as_str)
        .and_then(|d| d.parse::<chrono::NaiveDate>().ok());
    match (precision, date) {
        (EffectivePrecision::Date, Some(date)) if !instant_edited => EffectiveTiming::date_only(at, date),
        (precision, _) => EffectiveTiming::new(at, precision),
    }
}

/// The calendar date a result a review payload holds is stored with when it is accepted as it stands
/// ([`payload_timing`], or [`legacy_measured`] for an older one): the date its reference range is
/// judged on. An agent's proposed row carries no precision, so it is dated as an unspecified one. None
/// when the payload holds no readable instant.
pub fn payload_date(payload: &Value) -> Option<chrono::NaiveDate> {
    let at = crate::pyjson::parse_datetime(payload.get("observation")?.get("effective_at")?.as_str()?).ok()?;
    let precision = payload_precision(payload).ok()?;
    let timing = legacy_measured(payload, precision).unwrap_or_else(|| timing_at(payload, at, precision, false));
    Some(timing.calendar_date())
}

/// The result a review payload holds, with the timing and the part of its FHIR resource an accept with no
/// edits judges it by. None when the payload holds no readable result.
pub fn held_result(payload: &Value) -> Option<(ObservationIn, EffectiveTiming, Option<crate::fhir::ValuePart>)> {
    let mut obs = ObservationIn::from_json(payload.get("observation")?.clone()).ok()?;
    let precision = payload_precision(payload).ok()?;
    let timing = match legacy_measured(payload, precision) {
        Some(measured) => {
            obs.effective_at = measured.at();
            measured
        }
        None => payload_timing(payload, &obs, precision, false),
    };
    let src = &payload["src"];
    let part =
        (src["kind"] == "fhir_import").then(|| crate::fhir::ValuePart::of_import_ref(src["import_ref"].as_str()));
    Some((obs, timing, part))
}

/// `obs`, the result of `payload`, as its review card shows it, for the edits its reviewer made there
/// ([`crate::observations::ObservationEdit::against_shown`]), and those edits as they apply to it.
pub async fn shown_for_edit(
    conn: &mut PgConnection,
    payload: &Value,
    obs: ObservationIn,
    edit: crate::observations::ObservationEdit,
) -> Result<(ObservationIn, crate::observations::ObservationEdit)> {
    if !edit.reads_shown_range() {
        return Ok((obs, edit));
    }
    let Some((held, timing, part)) = held_result(payload) else {
        return Ok((obs, edit));
    };
    let hidden: Option<crate::observations::ShownRange> = payload
        .get(CARD_RANGE)
        .cloned()
        .map(serde_json::from_value)
        .transpose()?;
    let as_it_stands = crate::observations::Edited::default();
    match crate::observations::judged(conn, held, timing, part, &as_it_stands).await {
        Ok(now) => edit.against_shown(obs, now, hidden),
        // the card shows a result that cannot be judged as it was queued
        Err(Error::Invalid(_)) if hidden.is_some() => {
            let now = obs.clone();
            edit.against_shown(obs, now, hidden)
        }
        Err(Error::Invalid(_)) => Ok((obs, edit)),
        Err(e) => Err(e),
    }
}

/// The time a FHIR result queued before payloads carried a precision was measured, as its resource
/// states it. None when the payload has a precision, or the resource states only when it was issued.
fn legacy_measured(payload: &Value, precision: EffectivePrecision) -> Option<EffectiveTiming> {
    if precision != EffectivePrecision::Unspecified || payload["src"]["kind"] != "fhir_import" {
        return None;
    }
    let resource = payload["observation"]
        .get("fhir")
        .filter(|r| r["resourceType"] == "Observation")?;
    crate::fhir::time::observation_timing(resource)
        .filter(|measured| measured.precision() != EffectivePrecision::Unspecified)
}

/// An item queued before results were stored as judged with no pregnancy recorded (issue 517) holds
/// two lists of checks: `checks`, with a recorded pregnancy applied, and `routing_checks`, without
/// one. The second is what every item stores as `checks` now, so it takes its place.
pub fn settle_legacy_checks(payload: &mut Map<String, Value>) {
    if let Some(checks) = payload.shift_remove("routing_checks").filter(Value::is_array) {
        payload.insert("checks".into(), checks);
    }
}

/// Apply the auto-accept rule to one fact: commit it, or queue it for a person.
pub async fn route_fact(conn: &mut PgConnection, f: RouteFact<'_>) -> Result<RouteResult> {
    let decision = auto_accept(f.row_conf, f.checks, f.allowance, f.identity, f.threshold);
    if decision.auto {
        let status = if f.provisional { "provisional" } else { "current" };
        let committed = commit_observation(
            conn,
            f.observation,
            &SrcRef::New(f.src.clone()),
            CommitOptions {
                status,
                ..CommitOptions::new("auto")
            }
            .with_timing(&f.timing()),
        )
        .await?;
        return Ok(RouteResult {
            state: "auto_accepted",
            observation_id: Some(committed.id),
            src_id: Some(committed.src_id),
            review_item_id: None,
            reasons: Vec::new(),
        });
    }
    let mut payload = Map::new();
    payload.insert("observation".into(), serde_json::to_value(f.observation)?);
    payload.insert("src".into(), serde_json::to_value(f.src)?);
    payload.insert("checks".into(), serde_json::to_value(f.checks)?);
    payload.insert("allowance".into(), json!(f.allowance));
    payload.insert("identity".into(), json!(f.identity));
    payload.insert("row_conf".into(), json!(f.row_conf));
    payload.insert("why_not".into(), json!(decision.why_not));
    payload.insert("provisional".into(), json!(f.provisional));
    let timing = f.timing();
    if let Some(extra) = f.extra_payload {
        payload.extend(extra);
    }
    put_precision(&mut payload, timing.precision());
    // a date-only fact whose date is not the instant's own date carries it; otherwise the accept
    // reads the date from the instant ([`payload_timing`])
    if timing.precision() == EffectivePrecision::Date
        && let Some(date) = timing.stored_date().filter(|d| *d != timing.at().date_naive())
    {
        payload.insert(DATE_KEY.into(), json!(date.to_string()));
    }
    let household_id = household_of_profile(&mut *conn, f.observation.profile_id).await?;
    let item_id = create_item(
        conn,
        &ReviewItemIn {
            kind: "candidate_row".into(),
            household_id: Some(household_id),
            profile_id: Some(f.observation.profile_id),
            payload: Value::Object(payload),
            reasons: decision.reasons.clone(),
            document_id: f.observation.document_id,
            candidate_row_id: f.candidate_row_id,
            row_conf: Some(f.row_conf),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    Ok(RouteResult {
        state: "in_review",
        observation_id: None,
        src_id: None,
        review_item_id: Some(item_id),
        reasons: decision.reasons,
    })
}

/// The field of a stored row with the checks for all the accepted results it matches, the one that counts first,
/// when the agent was not told of all of them (issue 550). Only `ownhealth_normalize::show_held_judgement` reads it.
pub const HIDDEN_CHECKS: &str = "hidden_checks";

/// The field of a row a PDF import holds with one check for each stored result it matches (issue 551). What a check
/// says never depends on the other results, so the review card shows a reviewer exactly those of the results
/// they may read, in place of the row's own checks, and an archive holds the same. Never shown under this name.
pub const STORED_MATCHES: &str = "stored_matches";

/// The field of a changed value that the chosen date order moved to another day (#647): the earlier result it would
/// have replaced. The row was read as the newer edition of that result, so it shows only to who may read that one.
/// It decides who sees the item, and never shows.
pub const MOVED_FROM: &str = "moved_from_result";

/// The field [`accept_on_card`] gives the item it accepts, in memory only: the range its reviewer's card shows in
/// place of the one it hides (issue 586). One a stored item has is never read.
const CARD_RANGE: &str = "card_range";

/// The field [`accept_on_card`] gives an `amended_report`, or an update from the source, that it accepts, in memory
/// only: the version of the earlier result that the reviewer knows ([`OnCard`]), which the accept replaces. One a
/// stored item has is never read.
pub const SEEN_VERSION: &str = "seen_version";

/// The field of a row a PDF import holds that says how the printed value that gave the row its day was read (#655):
/// [`DATE_CLEAR`], or the order it was read in, `day_first` or `month_first`. Only the import and the answer to the
/// question about the date order write it. It stays with the row, as the document's printed dates can be those of a
/// page read later.
///
/// On a closed row it still says how the page was read. An accept that names the day does not change it, and nobody
/// reads it again: only a rejected row can be reopened, so nobody is asked about a day that a person named.
pub const DATE_READ_IN: &str = "date_read_in";

/// The value of [`DATE_READ_IN`] for a printed value that gives one day only, whichever order is chosen.
pub const DATE_CLEAR: &str = "clear";

/// How the date of a held row was read ([`DATE_READ_IN`]). None for a row held before the field was there, and for a
/// value nobody knows: the day of the row then decides alone.
pub fn date_read_in(payload: &Value) -> Option<&str> {
    payload[DATE_READ_IN]
        .as_str()
        .filter(|read| matches!(*read, DATE_CLEAR | "day_first" | "month_first"))
}

/// The field of a proposed change that says which sources its agent could read when it proposed it. It decides who
/// sees the item, and never shows.
pub const RECORD_SOURCE_ACCESS: &str = "record_source_access";

/// Archive rows keep the same candidate and page evidence as other PDF review.
pub fn archive_pdf(item: &ReviewItem) -> bool {
    item.kind == "candidate_row" && item.payload["archive_pdf"] == true
}

pub async fn accept_archive_link(
    conn: &mut PgConnection,
    perm: &crate::access::Permission,
    item: &ReviewItem,
    user: Uuid,
    target: Uuid,
) -> Result<Option<String>> {
    let locked = lock_item(conn, item.id, "open", Decision::Accept(None)).await?;
    if !archive_pdf(&locked) || locked.payload != item.payload {
        return Err(Error::Review("The source row changed. Refresh the preview.".into()));
    }
    // the link says that the row is a result of the target's day
    refuse_guessed_date(&mut *conn, &locked, None).await?;
    let mut source: SrcIn = serde_json::from_value(locked.payload["src"].clone())?;
    source.actor_kind = "user".into();
    source.actor_id = Some(user);
    source.import_ref = Some(format!("archive:review:{}", locked.id));
    let mut linked = crate::archive::link_many(
        conn,
        Some(perm),
        vec![(crate::archive::RecordKind::Observation, target, source)],
    )
    .await?;
    sqlx::query("update candidate_row set state = 'confirmed', observation_id = $1 where id = $2")
        .bind(target)
        .bind(locked.candidate_row_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("update review_item set status = 'accepted', decided_by = $1, decided_at = now(), result_ids = $2 where id = $3")
        .bind(user).bind([target].as_slice()).bind(locked.id).execute(conn).await?;
    Ok(linked.pop())
}

/// Store a candidate row from a document and route it (auto-accept or review).
pub async fn submit_candidate(
    conn: &mut PgConnection,
    run_id: Uuid,
    cand: &CandidateIn,
    allowance: &str,
    identity: &str,
    threshold: f64,
    provisional: bool,
) -> Result<RouteResult> {
    submit_candidate_with_mode(
        conn,
        run_id,
        cand,
        CandidateMode::Standard(allowance),
        identity,
        threshold,
        provisional,
    )
    .await
}

pub async fn submit_archive_candidate(
    conn: &mut PgConnection,
    run_id: Uuid,
    cand: &CandidateIn,
    identity: &str,
    threshold: f64,
    provisional: bool,
    timing: crate::archive::PrintedTiming,
) -> Result<RouteResult> {
    submit_candidate_with_mode(
        conn,
        run_id,
        cand,
        CandidateMode::Archive { timing },
        identity,
        threshold,
        provisional,
    )
    .await
}

enum CandidateMode<'a> {
    Standard(&'a str),
    Archive { timing: crate::archive::PrintedTiming },
}

async fn submit_candidate_with_mode(
    conn: &mut PgConnection,
    run_id: Uuid,
    cand: &CandidateIn,
    mode: CandidateMode<'_>,
    identity: &str,
    threshold: f64,
    provisional: bool,
) -> Result<RouteResult> {
    let document_id: Option<Uuid> = sqlx::query_scalar("select document_id from extraction_run where id = $1")
        .bind(run_id)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(document_id) = document_id else {
        return Err(Error::Review(format!("unknown extraction run {run_id}")));
    };
    let reasons = failed_reasons(&cand.checks);
    let bbox: Vec<f32> = cand.bbox.iter().map(|v| *v as f32).collect();
    let row_id: Uuid = sqlx::query_scalar(
        "insert into candidate_row (extraction_run_id, page_no, bbox, cells, row_conf, reasons) \
         values ($1, $2, $3, $4, $5, $6) returning id",
    )
    .bind(run_id)
    .bind(cand.page_no)
    .bind(&bbox)
    .bind(&cand.cells)
    .bind(cand.row_conf as f32)
    .bind(&reasons)
    .fetch_one(&mut *conn)
    .await?;
    let obs = ObservationIn {
        document_id: Some(document_id),
        candidate_row_id: Some(row_id),
        ..cand.observation.clone()
    };
    let src = SrcIn {
        profile_id: Some(obs.profile_id),
        document_id: Some(document_id),
        page_no: Some(cand.page_no),
        bbox: Some(cand.bbox),
        label: Some(region_label(&mut *conn, document_id, cand.page_no, Some(&obs.effective_at)).await?),
        extraction_run_id: Some(run_id),
        candidate_row_id: Some(row_id),
        ..SrcIn::new("document_region")
    }
    .validate()?;
    let mut extra = Map::new();
    extra.insert("cells".into(), cand.cells.clone());
    extra.insert("page_no".into(), json!(cand.page_no));
    extra.insert("bbox".into(), json!(cand.bbox));
    let allowance = match mode {
        CandidateMode::Standard(allowance) => allowance,
        CandidateMode::Archive { timing } => {
            extra.insert("archive_pdf".into(), json!(true));
            extra.insert(crate::archive::TIMING_KEY.into(), json!(timing));
            "agent"
        }
    };
    let result = route_fact(
        &mut *conn,
        RouteFact {
            threshold,
            provisional,
            candidate_row_id: Some(row_id),
            extra_payload: Some(extra),
            ..RouteFact::new(
                &obs,
                cand.effective_precision,
                &src,
                &cand.checks,
                cand.row_conf,
                allowance,
                identity,
            )
        },
    )
    .await?;
    sqlx::query("update candidate_row set state = $1, observation_id = $2 where id = $3")
        .bind(result.state)
        .bind(result.observation_id)
        .bind(row_id)
        .execute(conn)
        .await?;
    Ok(result)
}

// ---------------------------------------------------------------- decisions ----

pub async fn get_item(conn: &mut PgConnection, item_id: Uuid) -> Result<Option<ReviewItem>> {
    Ok(sqlx::query_as("select * from review_item where id = $1")
        .bind(item_id)
        .fetch_optional(conn)
        .await?)
}

async fn lock_item(conn: &mut PgConnection, item_id: Uuid, want: &str, decision: Decision<'_>) -> Result<ReviewItem> {
    Ok(lock_item_with(conn, item_id, want, decision, None).await?.item)
}

/// [`lock_item`] that answers an accepted move's locks too. `prelocked` is what a route that locked the
/// move itself holds.
async fn lock_item_with(
    conn: &mut PgConnection,
    item_id: Uuid,
    want: &str,
    decision: Decision<'_>,
    prelocked: Option<&DocumentState>,
) -> Result<LockedDecision> {
    let locked = review_locks::lock_review_decision(conn, item_id, decision, prelocked)
        .await?
        .ok_or_else(|| Error::Review(format!("review item {item_id} not found")))?;
    if locked.item.status != want {
        return Err(Error::Review(format!(
            "review item {item_id} is {}, not {want}",
            locked.item.status
        )));
    }
    Ok(locked)
}

/// Record on a received resource the parts an edited column feeds that the row's judgment does not
/// decide (its value, code, category, effective time): the commit builds them from the edited row on
/// the part of the resource the row's value came from (`fhir::stored_observation`), and the judged
/// parts (`interpretation`, `referenceRange`, the quantity's unit and code) from the judged row,
/// whatever was edited. The resource as sent is never changed: it is the row's `source_fhir`.
fn reconcile_fhir(mut obs: ObservationIn, edited: &BTreeSet<String>) -> ObservationIn {
    let mut parts = crate::fhir::Rebuilt::default();
    for column in edited {
        parts.of_column(column);
    }
    obs.fhir = obs.fhir.map(|received| received.rebuilding(parts));
    obs
}

/// The code of the refusal of a guessed date, for a page to lead to the question.
pub const DATE_ORDER_UNANSWERED: &str = "date_order_unanswered";

/// Its message. It names no date: the card shows them.
pub const DATE_ORDER_UNANSWERED_MESSAGE: &str = "The collection date of this result is not settled. \
     Choose the date order of the document first, or accept the result with its collection date.";

/// The code of the refusal of a result that has no collection date, for a page to ask for one.
pub const COLLECTION_DATE_MISSING: &str = "collection_date_missing";

/// Its message.
pub const COLLECTION_DATE_MISSING_MESSAGE: &str = "No collection date was read for this result. Accept it with the \
     day the sample was taken.";

/// The words that the `dates` check of the PDF import writes in its detail when it read no date at all. The row then
/// holds the moment of the import in place of a date (#648). An earlier version left them out on a page that mixes
/// day-first and month-first dates: [`NO_DATE_KEY`] tells such a row.
pub const NO_COLLECTION_DATE: &str = "no collection date";

/// What the PDF import writes in place of the day in the `report_key` (`provider:day:tail`) of a row when it read no
/// date at all. It did so before it knew pages of mixed formats, so every row held on one has it. An answer about the
/// date order that dates the row writes its day there.
pub const NO_DATE_KEY: &str = "nodate";

/// The flag of a printed report that says how much of its collection time was printed: a clock (`exact`), or a clock in
/// another zone, of which only the date counts (`date`). A midnight without the flag is a date alone. A clock without it
/// comes from an import before the flag existed, and it is not known which of the two it was.
pub const COLLECTED_PRECISION: &str = "collected_precision";

/// The flag of a printed report that says how each page writes its numbers: the page number and the language whose
/// separators its newest reading read the rows with. A report from an import before the flag existed has none.
pub const NUMBER_FORMATS: &str = "number_formats";

/// How much of the collection time `at` a printed report states. `flag` is its [`COLLECTED_PRECISION`], if it has one.
/// None when that is not known.
pub fn collected_precision(at: chrono::NaiveTime, flag: Option<&str>) -> Option<EffectivePrecision> {
    let date_alone = (at == chrono::NaiveTime::MIN).then_some(EffectivePrecision::Date);
    flag.and_then(EffectivePrecision::parse).or(date_alone)
}

/// The `report_key` that groups the rows a printed report gives for one draw: the template it was read with, the day,
/// and the printed sample number (hashed) or else the start of the report's own id.
pub fn draw_key(template: Option<&str>, day: Option<NaiveDate>, sample_hash: Option<&str>, document: Uuid) -> String {
    let day = day.map_or_else(|| NO_DATE_KEY.to_string(), |day| day.format("%Y-%m-%d").to_string());
    let tail = sample_hash.map_or_else(|| document.to_string()[..8].to_string(), str::to_string);
    format!("{}:{day}:{tail}", template.unwrap_or("generic"))
}

/// The `dates` check of a held row. Only the PDF import writes it: no other row takes its date from the printed ones.
fn dates_check(payload: &Value) -> Option<&Value> {
    payload["checks"].as_array()?.iter().find(|c| c["name"] == "dates")
}

/// Whether no date was read for a held row, so that its day is not one the report gives (#648). The page asks the
/// same (`undated` in ui/src/lib/logic/date_problems.ts): change both.
pub fn undated(payload: &Value) -> bool {
    dates_check(payload).is_some_and(|dates| {
        let said = dates["detail"].as_str().is_some_and(|d| d.contains(NO_COLLECTION_DATE));
        let key = payload["observation"]["report_key"].as_str();
        dates["ok"] == false && (said || key.and_then(|k| k.rsplit(':').nth(1)) == Some(NO_DATE_KEY))
    })
}

/// Whether the edits of an accept name the collection date, also when it is the one the card shows.
fn names_a_date(edits: Option<&Value>) -> bool {
    edits
        .and_then(|e| e.get("effective_at"))
        .and_then(Value::as_str)
        .is_some_and(|at| !at.trim().is_empty())
}

/// The calendar day the edits of an accept name, at the offset they write it with. An edit to an equal instant
/// at another offset changes no date-only result, so that day can be another one than the result is stored on.
pub fn named_day(edits: Option<&Value>) -> Option<NaiveDate> {
    let at = edits?.get("effective_at")?.as_str()?;
    Some(crate::pyjson::parse_datetime(at).ok()?.date_naive())
}

/// The calendar day a stored result shows, or None when it is gone.
pub async fn stored_day(conn: &mut PgConnection, observation: Uuid) -> Result<Option<NaiveDate>> {
    Ok(sqlx::query_scalar(
        "select coalesce(effective_date, (effective_at at time zone 'UTC')::date) \
         from observation where id = $1",
    )
    .bind(observation)
    .fetch_optional(conn)
    .await?)
}

/// The value of a result: what its report prints, and the reading that is stored beside it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct ResultValue {
    pub printed_value: String,
    #[serde(default)]
    pub printed_unit: Option<String>,
    #[serde(
        default,
        serialize_with = "row::decimal",
        deserialize_with = "crate::pyjson::opt_decimal::deserialize"
    )]
    pub value_num: Option<rust_decimal::Decimal>,
    #[serde(default)]
    pub value_cmp: Option<String>,
    #[serde(default)]
    pub value_text: Option<String>,
    #[serde(default)]
    pub unit_ucum: Option<String>,
}

/// A value with its codes: the one of a result in words, and the one of the unit that a source or a person gave, when
/// the printed unit does not say the same.
#[derive(sqlx::FromRow)]
struct GivenValue {
    #[sqlx(flatten)]
    value: ResultValue,
    /// The code of a result in words. A person can correct it and nothing else. A derivation keeps it. The card does
    /// not show it with the earlier value, so it is not in [`ResultValue`].
    value_code: Option<String>,
    /// `ref_basis.carried_ucum`. An archive approval can change it and nothing else of the value.
    given_ucum: Option<String>,
    /// Whether the result says how it was read (`ref_basis`). One stored or queued before that was kept does not name
    /// the code its source sent.
    has_basis: bool,
}

impl GivenValue {
    /// Whether this is another value than `read`. `unit_ucum` does not count: the server derives it, so it can
    /// change when nobody corrected the result. Neither does a given code when `read` cannot name its own: the next
    /// version writes down the one the source sent, also when a person changed only the date.
    fn differs_from(&self, read: &GivenValue) -> bool {
        let (now, then) = (&self.value, &read.value);
        read.has_basis && self.given_ucum != read.given_ucum
            || now.printed_value != then.printed_value
            || now.printed_unit != then.printed_unit
            || now.value_num != then.value_num
            || now.value_cmp != then.value_cmp
            || now.value_text != then.value_text
            || other_code(
                &now.printed_value,
                self.value_code.as_deref(),
                read.value_code.as_deref(),
            )
    }
}

/// Whether a result in words, printed as `printed` in both versions, has another code than the one it was read with. An
/// import can store such a result without a code, and a correction by hand reads one from the printed value. So that very
/// code beside no code is no correction: nobody changed the value. Any other code beside none is one.
fn other_code(printed: &str, now: Option<&str>, then: Option<&str>) -> bool {
    match (now, then) {
        (Some(code), None) | (None, Some(code)) => crate::titre::manual_text_code(printed) != Some(code),
        (now, then) => now != then,
    }
}

/// A stored result as it is now.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredNow {
    /// The version that `value` was read from.
    pub id: Uuid,
    /// Whether it is on file. When not, that version was withdrawn or replaced, and nothing can replace it.
    pub on_file: bool,
    pub day: NaiveDate,
    pub value: ResultValue,
    /// Whether a person gave it another value than its report prints or its source sent last, in its review or in a
    /// later correction. An update from the source that a person accepted is no correction.
    pub corrected: bool,
}

/// The result `observation` as it is stored now: its current version, or the named one when none is on file any more.
/// Without `later` always the named one. None when it is gone. A caller shows it only when the reader may read the
/// result in its later versions, and checks that after this read: a version can be stored in between.
pub async fn stored_now(conn: &mut PgConnection, observation: Uuid, later: bool) -> Result<Option<StoredNow>> {
    #[derive(sqlx::FromRow)]
    struct Live {
        id: Uuid,
        profile_id: Uuid,
        document_id: Option<Uuid>,
        candidate_row_id: Option<Uuid>,
        on_file: bool,
        day: NaiveDate,
        #[sqlx(flatten)]
        given: GivenValue,
    }
    let live: Option<Live> = sqlx::query_as(
        "with recursive line (id, depth) as ( \
           select id, 0 from observation where id = $1 \
           union all select o.id, line.depth + 1 from line join observation o on $2 and o.supersedes = line.id) \
         select o.id, o.profile_id, o.document_id, o.candidate_row_id, \
           o.status in ('current', 'provisional') as on_file, \
           coalesce(o.effective_date, (o.effective_at at time zone 'UTC')::date) as day, \
           o.printed_value, o.printed_unit, o.value_num, o.value_cmp, o.value_text, o.value_code, o.unit_ucum, \
           o.ref_basis->>'carried_ucum' as given_ucum, o.ref_basis is not null as has_basis \
         from line join observation o on o.id = line.id \
         order by o.status in ('current', 'provisional') desc, line.depth limit 1",
    )
    .bind(observation)
    .bind(later)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(live) = live else { return Ok(None) };
    // the review of the row keeps what was read, also when the accept changed it
    let reviewed: Option<Value> = sqlx::query_scalar(
        "select payload->'observation' from review_item \
         where document_id = $1 and candidate_row_id = $2 and status = 'accepted' \
           and payload->'observation'->>'printed_value' is not null \
         order by decided_at limit 1",
    )
    .bind(live.document_id)
    .bind(live.candidate_row_id)
    .fetch_optional(&mut *conn)
    .await?;
    // A result of a structured source has no row of a report. The last item accepted as one of its versions keeps
    // what the source sent then: it is an item of that version's own document, whose items an index gives. An archive
    // row that only cites the result names it too, and has a row of its own. `offset 0` keeps the planner from opening
    // the payload of an item before it knows that the item names the version.
    let from_report = reviewed.is_some();
    let reviewed = match reviewed {
        None if live.candidate_row_id.is_none() => {
            sqlx::query_scalar(
                "with recursive line (id, depth) as ( \
                   select $1::uuid, 0 \
                   union all select o.supersedes, line.depth + 1 from line join observation o on o.id = line.id \
                     where o.supersedes is not null and o.candidate_row_id is null) \
                 select item.payload->'observation' from line join observation o on o.id = line.id \
                 cross join lateral ( \
                   select r.payload, r.decided_at from review_item r \
                   where r.document_id = o.document_id and o.id = any(r.result_ids) and r.profile_id = $2 \
                     and r.status = 'accepted' and r.kind = 'candidate_row' and r.candidate_row_id is null \
                   offset 0) item \
                 where item.payload->'observation'->>'printed_value' is not null \
                 order by line.depth, item.decided_at limit 1",
            )
            .bind(live.id)
            .bind(live.profile_id)
            .fetch_optional(&mut *conn)
            .await?
        }
        reviewed => reviewed,
    };
    // one of another shape counts as not there: it must not take the whole review list with it
    let reviewed = reviewed.and_then(|read: Value| {
        let given_ucum = read["ref_basis"]["carried_ucum"].as_str().map(str::to_string);
        let value_code = read["value_code"].as_str().map(str::to_string);
        // a report's row has only the code that a person gave it, so none is named when there is none
        let has_basis = from_report || read["ref_basis"].is_object();
        let value = serde_json::from_value(read).ok()?;
        Some(GivenValue {
            value,
            value_code,
            given_ucum,
            has_basis,
        })
    });
    let read: GivenValue = match reviewed {
        Some(read) => read,
        // a row that needed no review: its first version is what was read
        None => {
            sqlx::query_as(
                "with recursive line (id, depth) as ( \
                   select $1::uuid, 0 \
                   union all select earlier.id, line.depth + 1 from line join observation o on o.id = line.id \
                     join observation earlier on earlier.id = o.supersedes \
                       and earlier.candidate_row_id is not distinct from o.candidate_row_id) \
                 select o.printed_value, o.printed_unit, o.value_num, o.value_cmp, o.value_text, o.value_code, o.unit_ucum, \
                   o.ref_basis->>'carried_ucum' as given_ucum, o.ref_basis is not null as has_basis \
                 from line join observation o on o.id = line.id order by line.depth desc limit 1",
            )
            .bind(live.id)
            .fetch_one(&mut *conn)
            .await?
        }
    };
    Ok(Some(StoredNow {
        id: live.id,
        on_file: live.on_file,
        day: live.day,
        corrected: live.given.differs_from(&read),
        value: live.given.value,
    }))
}

/// Refuse to store the date of a held result while it is only a guess (#647): its `dates` check failed,
/// the document's printed dates read as two different days (`flags.date_order.unclear`), nobody chose the
/// order, and the accept names no `effective_at`. An accept that names the date the card shows confirms it.
/// Once an order is chosen, a row on another day than it gives is refused when its check failed, or when its date
/// was read in the order that was not chosen, also after a page read later replaced the printed dates (#655). A row
/// that does not say how it was read is refused on the day of that other order: an earlier version did not date
/// every row again. A clear date that passed its check is not refused. The same answer, given once more, dates the
/// row.
///
/// A row without any date is refused too, until the accept names its day (#648). The question about the order comes
/// first, as its answer can give the row a date. An item outlives a document that was moved and then deleted: nobody can
/// be asked about its order any more, and a row without a date is refused all the same.
///
/// Call it under the decision's locks: a choice locks the document against every decision on its rows, so
/// an accept sees either no answer, or the answer together with the row's new date.
async fn refuse_guessed_date(conn: &mut PgConnection, item: &ReviewItem, edits: Option<&Value>) -> Result<()> {
    if names_a_date(edits) || !matches!(item.kind.as_str(), "candidate_row" | "amended_report") {
        return Ok(());
    }
    let Some(dates) = dates_check(&item.payload) else {
        return Ok(());
    };
    let order: Option<Value> = match item.document_id {
        Some(document_id) => sqlx::query_scalar("select flags->'date_order' from document where id = $1")
            .bind(document_id)
            .fetch_optional(conn)
            .await?
            .flatten(),
        None => None,
    };
    let stored = item.payload["observation"]["effective_at"].as_str().unwrap_or_default();
    if order.is_some_and(|order| guessed_day(&order, stored, dates["ok"] == false, date_read_in(&item.payload))) {
        return Err(Error::coded(
            DATE_ORDER_UNANSWERED,
            DATE_ORDER_UNANSWERED_MESSAGE,
            json!({}),
            true,
        ));
    }
    if undated(&item.payload) {
        return Err(Error::coded(
            COLLECTION_DATE_MISSING,
            COLLECTION_DATE_MISSING_MESSAGE,
            json!({}),
            true,
        ));
    }
    Ok(())
}

/// The code of the question whether a corrected archive reading is another result than a saved one.
pub const RESULT_MAY_BE_SAVED: &str = "result_may_be_saved";

/// Its message.
pub const RESULT_MAY_BE_SAVED_MESSAGE: &str = "A saved result may already hold this value, so nothing was stored. \
     Reject the row, or save it as a separate result.";

/// What a person decided on when they corrected an archive row: the preview, and the question they answered.
#[derive(Clone, Copy)]
pub struct ArchiveAnswer<'a> {
    pub version: &'a str,
    /// The `question` of the refusal that the person answered with "this is a separate result".
    pub separate_for: Option<&'a str>,
}

/// The identity of a question to a person: its kind and what it is about, whatever the order of the keys. It
/// keeps a "yes" from counting for another question. It is no secret and gives no access.
fn question_id(kind: &str, mut about: Value) -> String {
    about.sort_all_objects();
    format!("v1:{}", hex::encode(Sha256::digest(json!([kind, about]).to_string())))
}

/// Ask before a corrected archive reading is stored beside a saved result that is, or may be, the same one
/// (#652), by the rule of the import. A correction can give the row the value, the unit or the test of a saved
/// result, so `obs` is the reading as it would be stored. `replaced` is the version this accept replaces.
/// The reading is stored when `answer` is the answer to exactly this question: this row, these edits, this
/// preview and these saved results.
///
/// Only a caller who may read every lab result can correct an archive row, and only lab results count here, as
/// in the preview: the question tells nobody about a result that they may not see.
async fn ask_if_saved(
    conn: &mut PgConnection,
    item: &ReviewItem,
    edits: Option<&Value>,
    answer: ArchiveAnswer<'_>,
    obs: &ObservationIn,
    replaced: Option<Uuid>,
) -> Result<()> {
    use crate::archive::PrintedTiming;
    use crate::dedup::{ObservationMatch, lock_manual_entry, match_observations};
    // a result typed by hand at the same time is either found here or waits
    lock_manual_entry(&mut *conn, obs.profile_id, &obs.alias_group).await?;
    let lab: Option<String> = sqlx::query_scalar("select provider_name from document where id = $1")
        .bind(item.document_id)
        .fetch_optional(&mut *conn)
        .await?
        .flatten();
    let time_known = PrintedTiming::of_payload(&item.payload) == PrintedTiming::Exact;
    let matches: Vec<Uuid> = match_observations(&mut *conn, obs, lab.as_deref(), time_known)
        .await?
        .into_iter()
        .filter_map(|found| match found {
            ObservationMatch::Same { observation_id } | ObservationMatch::Review { observation_id, .. } => {
                Some(observation_id)
            }
            ObservationMatch::New => None,
        })
        .collect();
    let saved: Vec<Uuid> = sqlx::query_scalar(
        "select id from observation where id = any($1) and category = 'laboratory'
         and id is distinct from $2 order by id",
    )
    .bind(&matches)
    .bind(replaced)
    .fetch_all(conn)
    .await?;
    if saved.is_empty() {
        return Ok(());
    }
    let question = question_id(
        "separate",
        json!({"row": item.id, "edits": edits, "version": answer.version, "matches": saved}),
    );
    if answer.separate_for != Some(question.as_str()) {
        return Err(Error::coded(
            RESULT_MAY_BE_SAVED,
            RESULT_MAY_BE_SAVED_MESSAGE,
            json!({"result_ids": saved, "question": question}),
            true,
        ));
    }
    Ok(())
}

/// Whether the day of `stored` (an ISO instant) is only one of the days the printed date can mean.
/// `order` is the document's `flags.date_order`. In each order the date is the one the import takes: the
/// collection date, or the report date when no collection date reads in that order. Not a guess when every
/// order that reads one gives the stored day. Without readings nothing shows that they agree, so it is one.
/// Once an order is chosen, only its own day counts.
///
/// A page read later (OCR) can settle the order of a document that nobody was asked about yet. The rows read
/// before it keep the first reading, so they are held to that order as to a chosen one.
///
/// `failed` says that the row's `dates` check failed. For a date that passed, `read_in` ([`date_read_in`]) says how it
/// was read. A clear one is no guess. Once an order is chosen, a date read in that order is no guess either, and one
/// read in the other order is, when the chosen one now gives another day. Without `read_in`, a date that passed is a
/// guess only on the day of the order that was not chosen: any other day comes from another page of the document.
fn guessed_day(order: &Value, stored: &str, failed: bool, read_in: Option<&str>) -> bool {
    let day_in = |o: &str| {
        let read = &order["readings"][o];
        read["collected"].as_str().or_else(|| read["reported"].as_str())
    };
    let day = stored.get(..10).unwrap_or_default();
    let settled = match order["chosen"].as_str() {
        None if order["unclear"] == false => order["read_as"].as_str(),
        chosen => chosen,
    };
    if let Some(settled) = settled {
        let other = if settled == "day_first" {
            "month_first"
        } else {
            "day_first"
        };
        let misread = match read_in {
            Some(DATE_CLEAR) => false,
            Some(used) if order["chosen"].is_string() => used != settled,
            _ => day_in(other) == Some(day),
        };
        return day_in(settled).is_some_and(|d| d != day) && (failed || misread);
    }
    if !failed || order["unclear"] != true {
        return false;
    }
    let read: Vec<&str> = ["day_first", "month_first"].into_iter().filter_map(day_in).collect();
    read.is_empty() || read.iter().any(|d| *d != day)
}

fn accept_candidate_boxed<'c>(
    conn: &'c mut PgConnection,
    item: &'c ReviewItem,
    user_id: Uuid,
    edits: Option<&'c Value>,
) -> BoxFuture<'c, Result<Vec<Uuid>>> {
    Box::pin(accept_candidate(conn, item, user_id, edits, false, None))
}

/// The version that an update of the stored result `named` replaces, held until the request ends. It is the newest one
/// when `named` was only derived again since the import and still reads the same (#651), or when it is `seen`, a
/// version that the caller checked for its reader ([`OnCard`]). Otherwise it is `named` itself, which the write
/// refuses when another version replaced it.
async fn updated_version(conn: &mut PgConnection, named: Uuid, seen: Option<&str>) -> Result<Uuid> {
    let newest = review_locks::hold_newest_version(&mut *conn, named).await?;
    if newest == named || seen == Some(newest.to_string().as_str()) {
        return Ok(newest);
    }
    let earlier = get_observation(&mut *conn, named).await?;
    let later = get_observation(&mut *conn, newest).await?;
    let same = earlier
        .zip(later)
        .is_some_and(|(earlier, later)| only_derived_again(&earlier, &later));
    Ok(if same { newest } else { named })
}

async fn accept_candidate(
    conn: &mut PgConnection,
    item: &ReviewItem,
    user_id: Uuid,
    edits: Option<&Value>,
    archive_reexpression: bool,
    ask: Option<ArchiveAnswer<'_>>,
) -> Result<Vec<Uuid>> {
    let payload = &item.payload;
    let received = payload
        .get("observation")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    // a reviewer changes only the columns `ObservationEdit` lists; the resource is what arrived
    let edit = crate::observations::ObservationEdit::from_json(edits)?;
    let obs = ObservationIn::from_json(Value::Object(received.clone()))?;
    let precision = payload_precision(payload)?;
    let (obs, edit) = shown_for_edit(conn, payload, obs, edit).await?;
    let (mut obs, edited, reread) = edit.apply_with_archive(obs, precision, archive_reexpression)?;
    let mut timing = payload_timing(payload, &obs, precision, edited.contains("effective_at"));
    // Recover a legacy measurement time without replacing a reviewer edit or promoting issued.
    if !edited.contains("effective_at")
        && let Some(measured) = legacy_measured(payload, precision)
    {
        timing = measured;
        obs.effective_at = timing.at();
    }
    let mut src_json = payload
        .get("src")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    src_json.insert("actor_kind".into(), json!("user"));
    src_json.insert("actor_id".into(), json!(user_id.to_string()));
    let src: SrcIn = serde_json::from_value(Value::Object(src_json)).map_err(|e| Error::Invalid(e.to_string()))?;
    let src = src.validate()?;
    let version = if let Some(old) = payload
        .get("supersedes")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Version::Changed(Uuid::parse_str(old).map_err(|e| Error::Invalid(e.to_string()))?)
    } else if let Some((tail, resource)) = received_identity(payload) {
        let identity = ResourceIdentity {
            table: "observation",
            tail: &tail,
            resource,
            medicine: None,
        };
        lock_versions(conn, obs.profile_id).await?;
        reviewed_version(conn, item, user_id, &identity, !edited.is_empty()).await?
    } else {
        Version::New(Kept::default())
    };
    let (previous, kept) = match version {
        Version::Unchanged => return Ok(Vec::new()),
        Version::New(kept) => (None, kept),
        Version::Changed(old) | Version::Hidden(old) => (Some(old), Kept::default()),
    };
    // judged again as it is stored, with any reviewer edits: the range, flag and basis every other
    // writer and rederive give it, reading the unit of the part of the resource its value came from
    let received =
        (src.kind == "fhir_import").then(|| crate::fhir::ValuePart::of_import_ref(src.import_ref.as_deref()));
    let obs = crate::observations::judged(&mut *conn, obs, timing, received, &reread).await?;
    if let Some(answer) = ask {
        ask_if_saved(&mut *conn, item, edits, answer, &obs, previous).await?;
    }
    // the edited value and code parts of the resource are built from the edited columns; the
    // commit builds the flag, range, unit and date from the judged row, so the export never carries
    // one the row does not store; the parts nobody edited stay as received
    let mut obs = reconcile_fhir(obs, &edited);
    crate::observations::keep_labels(&mut obs, kept.labels);
    let src = SrcRef::New(src);
    let provisional = payload.get("provisional").and_then(Value::as_bool).unwrap_or(false);
    let options = CommitOptions {
        status: if provisional { "provisional" } else { "current" },
        reviewed_by: Some(user_id),
        ..CommitOptions::new("person")
    }
    .with_timing(&timing);
    let mut committed = None;
    let mut withdrawn = None;
    if let Some(named) = previous {
        let old = updated_version(&mut *conn, named, payload[SEEN_VERSION].as_str()).await?;
        // A changed upstream version replaces the value it corrects. If that one was withdrawn meanwhile,
        // the correction becomes the version after it, and the withdrawn one stays withdrawn. Any other refusal
        // (superseded by another correction, missing, another profile) stands: falling back there
        // would leave the fact with two current versions.
        match supersede_observation_with_options(&mut *conn, old, &obs, &src, "updated at the source", &options).await {
            Ok(c) => committed = Some(c),
            Err(e @ Error::Lifecycle(_)) => {
                let Some((last, labels)) =
                    crate::lifecycle::last_withdrawn(&mut *conn, "observation", old, obs.profile_id).await?
                else {
                    return Err(e);
                };
                crate::observations::keep_labels(&mut obs, labels);
                withdrawn = Some(last);
            }
            Err(e) => return Err(e),
        }
    }
    let committed = match committed {
        Some(c) => c,
        // linked to the withdrawn version, so that a sensitive label on this one or a later one closes that one too
        None => {
            let options = CommitOptions {
                supersedes: withdrawn,
                ..options
            };
            commit_observation(&mut *conn, &obs, &src, options).await?
        }
    };
    if let Some(row_id) = item.candidate_row_id {
        sqlx::query("update candidate_row set state = 'confirmed', observation_id = $1 where id = $2")
            .bind(committed.id)
            .bind(row_id)
            .execute(conn)
            .await?;
    }
    Ok(vec![committed.id])
}

#[derive(Default)]
struct AcceptOpts<'a> {
    archive_reexpression: bool,
    ask_if_saved: Option<ArchiveAnswer<'a>>,
    can_touch_cycle: bool,
    card: OnCard,
}

/// What an accept takes from the card its reviewer saw.
#[derive(Default)]
pub struct OnCard {
    /// The range the card shows in place of the one it hides (`ownhealth_normalize::hidden_card_range`). Edits of
    /// the range are made on it (issue 586).
    pub range: Option<Value>,
    /// The newest version of the earlier result of an `amended_report`, or of the result that an update from the source
    /// names. The caller holds it ([`review_locks::hold_newest_version`]) and checked that it is the one on the card
    /// its reviewer saw, or that it shows them the same result as the version the item names. The card of an update
    /// does not show that result, so there only the second counts.
    pub seen_version: Option<Uuid>,
}

/// Accept an open item (with optional edits). Returns the ids of the rows it created. A kind whose
/// accept moves files needs the blob store: [`accept_with`].
pub async fn accept(conn: &mut PgConnection, item_id: Uuid, user_id: Uuid, edits: Option<&Value>) -> Result<Vec<Uuid>> {
    accept_in(conn, None, item_id, user_id, edits, None, AcceptOpts::default()).await
}

/// [`accept`] with what the reviewer saw on the card.
pub async fn accept_on_card(
    conn: &mut PgConnection,
    item_id: Uuid,
    user_id: Uuid,
    edits: Option<&Value>,
    card: OnCard,
) -> Result<Vec<Uuid>> {
    let opts = AcceptOpts {
        card,
        ..AcceptOpts::default()
    };
    accept_in(conn, None, item_id, user_id, edits, None, opts).await
}

/// [`accept`] for the clinical archive PDF approval route, opting into archive re-expression rules
/// (bound conversion on unit scale changes, analyte-change bound clearing, and keeping chosen identity).
/// With `ask`, a reading that a saved result may already hold is stored only with the answer to that question
/// ([`RESULT_MAY_BE_SAVED`]).
pub async fn accept_archive_pdf(
    conn: &mut PgConnection,
    item_id: Uuid,
    user_id: Uuid,
    edits: Option<&Value>,
    ask: Option<ArchiveAnswer<'_>>,
) -> Result<Vec<Uuid>> {
    accept_in(
        conn,
        None,
        item_id,
        user_id,
        edits,
        None,
        AcceptOpts {
            archive_reexpression: true,
            ask_if_saved: ask,
            ..AcceptOpts::default()
        },
    )
    .await
}

/// [`accept`] with the blob store, which a `document_identity` accept needs to move the document's
/// files to the new profile's key. `can_touch_cycle` must be `true` only when the caller holds
/// Cycle authority (`CYCLE_DATA`) on the document's source profile.
pub async fn accept_with(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    item_id: Uuid,
    user_id: Uuid,
    edits: Option<&Value>,
    prelocked: Option<&DocumentState>,
    can_touch_cycle: bool,
) -> Result<Vec<Uuid>> {
    accept_in(
        conn,
        Some(blobs),
        item_id,
        user_id,
        edits,
        prelocked,
        AcceptOpts {
            can_touch_cycle,
            ..AcceptOpts::default()
        },
    )
    .await
}

/// Returns the profile id to lock `FOR NO KEY UPDATE` before locking `review_item` for family
/// approvals (GEDCOM `family_proposal`, FHIR `FamilyMemberHistory`, and the shared-relative kinds,
/// whose keep-local and endpoint writes need that mode), matching `delete_profile`. The profile is
/// taken in that mode before the document: a shared lock upgraded after the document is locked
/// waits on a bulk review of the same file that holds its own shared lock and waits on the
/// document (#305 review round 2, finding 6).
pub fn family_approval_profile(item: &ReviewItem) -> Option<Uuid> {
    if crate::family::intake::is_family_kind(&item.kind) {
        return item.profile_id;
    }
    let is_family = item.kind == crate::gedcom::KIND
        || (item.kind == "fhir_unmapped"
            && item.payload.get("projection").and_then(Value::as_str) == Some("family_member"));
    if !is_family {
        return None;
    }
    item.profile_id.or_else(|| {
        item.payload
            .get("member")
            .and_then(|m| m.get("profile_id"))
            .and_then(Value::as_str)
            .and_then(|s| Uuid::parse_str(s).ok())
    })
}

/// The profile whose household's shared family history an accept of `item` may write: family
/// approvals, agent proposals (they may correct a shared relative) and document moves (they move
/// placements). Its history head is locked before any other lock, as every shared writer does.
fn family_history_profile(item: &ReviewItem) -> Option<Uuid> {
    family_approval_profile(item).or_else(|| writes_family_history(item).then_some(item.profile_id).flatten())
}

/// Whether an accept of `item` may write shared family history: family approvals, agent proposals
/// (they may correct a shared relative) and document moves (they move placements).
fn writes_family_history(item: &ReviewItem) -> bool {
    family_approval_profile(item).is_some()
        || matches!(
            item.kind.as_str(),
            "agent_proposal"
                | "mcp_change"
                | "document_identity"
                | "family_link"
                | "family_change"
                | "family_conflict"
                | "family_adopt"
        )
}

/// Proof that the caller of an accept may act on its item. [`lock_family_history`] takes one, so
/// nobody waits on a household's history head before that check has run: a caller without access
/// gets their answer at once, as for an unknown id, and learns nothing from the wait (#305 review
/// round 3, finding 1). The REST accept route makes it from its caller check, for every kind.
#[must_use]
pub struct Cleared<'a>(&'a ReviewItem);

impl<'a> Cleared<'a> {
    /// The proof for `item`, made by a caller check that has just passed for it, and nowhere else.
    pub fn checked(item: &'a ReviewItem) -> Self {
        Cleared(item)
    }
}

/// Lock the household history head an accept of the cleared item may write, before any profile,
/// document or item lock (section 5.7). A conflict item may name no profile; it locks its
/// household's head. The REST accept route and [`accept`] both take it first (#305 review,
/// finding 9).
pub async fn lock_family_history(conn: &mut PgConnection, cleared: &Cleared<'_>) -> Result<()> {
    lock_history_for(conn, cleared.0).await
}

/// [`lock_family_history`] for the callers of [`accept`], which check the caller before they call.
/// An item of a kind that may write shared family history locks its profile's household head, and
/// one that names no profile (a conflict, a file that was unassigned when its item opened) its own
/// household's: the accept may still reach the history through the file's later placements, and the
/// head must come before the profile locks it takes on the way (#305 review round 5).
async fn lock_history_for(conn: &mut PgConnection, item: &ReviewItem) -> Result<()> {
    if let Some(profile_id) = family_history_profile(item) {
        crate::family::shared::lock_history_of_profile(conn, profile_id).await?;
    } else if writes_family_history(item)
        && let Some(household) = item.household_id
    {
        crate::family::shared::lock_history(conn, household).await?;
    }
    Ok(())
}

/// The destination of a document identity approval, shared with its authorization check.
pub fn identity_destination(item: &ReviewItem, edits: Option<&Value>) -> Result<Option<Uuid>> {
    let edited = edits
        .and_then(|e| e.get("profile_id"))
        .filter(|value| !value.is_null())
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| Error::Invalid("edits.profile_id must be a string".into()))
        })
        .transpose()?;
    Ok(edited
        .filter(|s| !s.is_empty())
        .or_else(|| item.payload["suggested_profile_id"].as_str())
        .and_then(|s| Uuid::parse_str(s).ok()))
}

async fn accept_in(
    conn: &mut PgConnection,
    blobs: Option<&BlobStore>,
    item_id: Uuid,
    user_id: Uuid,
    edits: Option<&Value>,
    prelocked: Option<&DocumentState>,
    opts: AcceptOpts<'_>,
) -> Result<Vec<Uuid>> {
    let AcceptOpts {
        archive_reexpression,
        ask_if_saved,
        can_touch_cycle,
        card,
    } = opts;
    let mut decision = conn.begin().await?;
    let conn = &mut *decision;
    // the household history head comes before the decision's profile, document and item locks, in the
    // decision's own transaction: on a bare connection a head taken before it would end at once
    if let Some(existing) = get_item(&mut *conn, item_id).await? {
        lock_history_for(&mut *conn, &existing).await?;
    }
    let LockedDecision { mut item, change } =
        lock_item_with(&mut *conn, item_id, "open", Decision::Accept(edits), prelocked).await?;
    if let Some(payload) = item.payload.as_object_mut() {
        payload.shift_remove(CARD_RANGE);
        payload.shift_remove(SEEN_VERSION);
        if let Some(range) = card.range {
            payload.insert(CARD_RANGE.into(), range);
        }
        if let Some(version) = card.seen_version {
            payload.insert(SEEN_VERSION.into(), json!(version));
        }
    }
    if archive_reexpression && !archive_pdf(&item) {
        return Err(Error::Review(
            "archive approval only applies to clinical archive PDF review items".into(),
        ));
    }
    let moving = MOVING_HANDLERS.read().ok().and_then(|m| m.get(&item.kind).copied());
    let handler = accept_handler(&item.kind);
    if moving.is_none() && handler.is_none() {
        return Err(Error::Review(format!(
            "items of kind {} cannot be accepted; dismiss them instead",
            item.kind
        )));
    }
    let edits = edits.filter(|e| !e.is_null() && e.as_object().is_none_or(|m| !m.is_empty()));
    if item.kind != "document_identity"
        && let Some(Value::Object(e)) = edits
    {
        let nested: Vec<&String> = e
            .get("payload")
            .and_then(Value::as_object)
            .map(|m| m.keys().collect())
            .unwrap_or_default();
        let keys: BTreeSet<&str> = e.keys().chain(nested).map(String::as_str).collect();
        let fixed: Vec<&str> = FIXED_EDIT_KEYS.iter().copied().filter(|k| keys.contains(k)).collect();
        if !fixed.is_empty() {
            return Err(Error::Review(format!("edits cannot change {}", fixed.join(", "))));
        }
    }
    refuse_guessed_date(&mut *conn, &item, edits).await?;
    let created = match (moving, handler, blobs) {
        (Some(h), _, Some(blobs)) => {
            h(
                &mut *conn,
                blobs,
                &item,
                change.as_ref(),
                user_id,
                edits,
                can_touch_cycle,
            )
            .await?
        }
        (Some(_), _, None) => {
            return Err(Error::Other(anyhow::anyhow!(
                "items of kind {} move files: accept them with the blob store",
                item.kind
            )));
        }
        (None, Some(h), _) => {
            if archive_reexpression {
                accept_candidate(&mut *conn, &item, user_id, edits, true, ask_if_saved).await?
            } else {
                h(&mut *conn, &item, user_id, edits).await?
            }
        }
        (None, None, _) => Vec::new(), // refused above
    };
    // a handler that closed the item itself (a family item whose file moved) keeps that decision
    sqlx::query("update review_item set status = 'accepted', decided_by = $1, decided_at = now(), result_ids = $2 where id = $3 and status = 'open'")
        .bind(user_id)
        .bind(&created)
        .bind(item_id)
        .execute(&mut *conn)
        .await?;
    // After the last write: an upgrade that has committed before this check is refused, for a new record as for an
    // update.
    if !created.is_empty() {
        crate::migrate::refuse_newer_schema(&mut *conn).await?;
    }
    decision.commit().await?;
    Ok(created)
}

/// A rejected row never becomes a fact; the item keeps what was read, so it can be reopened.
pub async fn reject(conn: &mut PgConnection, item_id: Uuid, user_id: Uuid, reason: &str) -> Result<()> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(Error::Review("a rejection needs a reason".into()));
    }
    let mut decision = conn.begin().await?;
    let conn = &mut *decision;
    let item = lock_item(&mut *conn, item_id, "open", Decision::Change).await?;
    sqlx::query(
        "update review_item set status = 'rejected', decided_by = $1, decided_at = now(), decision_reason = $2 where id = $3",
    )
    .bind(user_id)
    .bind(reason)
    .bind(item_id)
    .execute(&mut *conn)
    .await?;
    if let Some(row_id) = item.candidate_row_id {
        sqlx::query("update candidate_row set state = 'rejected' where id = $1")
            .bind(row_id)
            .execute(&mut *conn)
            .await?;
    }
    decision.commit().await?;
    Ok(())
}

pub async fn reopen(conn: &mut PgConnection, item_id: Uuid, _user_id: Uuid) -> Result<()> {
    let mut decision = conn.begin().await?;
    let conn = &mut *decision;
    let item = lock_item(&mut *conn, item_id, "rejected", Decision::Change).await?;
    if item.kind == "source_gap" {
        return Err(Error::Review("OwnHealth manages this sync alert automatically.".into()));
    }
    // rejecting an assistant upload deletes its staged bytes, so it cannot come back
    if item.ref_table.as_deref() == Some("import_transfer") {
        return Err(Error::Review(
            "This upload was discarded and its file deleted. Send the file again to review it.".into(),
        ));
    }
    sqlx::query(
        "update review_item set status = 'open', decided_by = null, decided_at = null, decision_reason = null where id = $1",
    )
    .bind(item_id)
    .execute(&mut *conn)
    .await?;
    if let Some(row_id) = item.candidate_row_id {
        sqlx::query("update candidate_row set state = 'in_review' where id = $1")
            .bind(row_id)
            .execute(&mut *conn)
            .await?;
    }
    decision.commit().await?;
    Ok(())
}

/// For informational items (job_failed, restore_check_failed, rederive_diff).
pub async fn dismiss(conn: &mut PgConnection, item_id: Uuid, user_id: Uuid, reason: Option<&str>) -> Result<()> {
    let mut decision = conn.begin().await?;
    let conn = &mut *decision;
    lock_item(&mut *conn, item_id, "open", Decision::Change).await?;
    sqlx::query(
        "update review_item set status = 'dismissed', decided_by = $1, decided_at = now(), decision_reason = $2 where id = $3",
    )
    .bind(user_id)
    .bind(reason)
    .bind(item_id)
    .execute(&mut *conn)
    .await?;
    decision.commit().await?;
    Ok(())
}

/// Accept every open candidate row of a document that passed every check and has
/// row_conf >= min_row_conf. Rows with any reason code stay open. Returns accepted item ids.
pub async fn bulk_accept(
    conn: &mut PgConnection,
    document_id: Uuid,
    user_id: Uuid,
    min_row_conf: f64,
) -> Result<Vec<Uuid>> {
    let mut decision = conn.begin().await?;
    let conn = &mut *decision;
    let Some(profile_id) = review_locks::lock_assigned_document(conn, document_id).await? else {
        decision.rollback().await?;
        return Ok(Vec::new());
    };
    let mut ids = Vec::new();
    for item in lock_bulk_candidates(&mut *conn, document_id, profile_id, min_row_conf, false, |_| true).await? {
        accept(&mut *conn, item.id, user_id, None).await?;
        ids.push(item.id);
    }
    decision.commit().await?;
    Ok(ids)
}

/// Lock and recheck every eligible candidate that `keep` admits, before any of them is decided, in one
/// set ([`review_locks::lock_bulk_candidates`]). They come back in queue order.
pub async fn lock_bulk_candidates(
    conn: &mut PgConnection,
    document: Uuid,
    profile: Uuid,
    min_row_conf: f64,
    dated: bool,
    keep: impl Fn(&ReviewItem) -> bool + Sync,
) -> Result<Vec<ReviewItem>> {
    review_locks::lock_bulk_candidates(conn, document, profile, min_row_conf, dated, &keep).await
}

/// Hints for the open, high-confidence candidates that may be eligible for bulk review.
pub async fn bulk_candidates(conn: &mut PgConnection, document_id: Uuid, min_row_conf: f64) -> Result<Vec<ReviewItem>> {
    Ok(sqlx::query_as(
        "select * from review_item where document_id = $1 and kind = 'candidate_row' and status = 'open'
         and reasons = '{}' and coalesce(row_conf, 0) >= $2 order by created_at, id",
    )
    .bind(document_id)
    .bind(min_row_conf)
    .fetch_all(conn)
    .await?)
}

/// The filters of `list_items`. `profile_ids: Some(..)` keeps those profiles and household items
/// (profile_id null); `status: None` means every status.
#[derive(Debug, Clone)]
pub struct ItemQuery {
    pub household_id: Option<Uuid>,
    pub profile_ids: Option<Vec<Uuid>>,
    pub status: Option<String>,
    pub kind: Option<String>,
    pub document_id: Option<Uuid>,
    pub limit: i64,
    pub offset: i64,
    /// Only rows after this one in the list's order (`created_at`, `id`): a scan that reads the queue
    /// a batch at a time seeks past the last row it read, so a row closed in between moves no open row
    /// out of reach, as a raw offset would.
    pub after: Option<(DateTime<Utc>, Uuid)>,
    /// The profiles that the minor rule applies to now. The guardians of such a person have their own ClinVar alerts
    /// (`clinvar_alert`), and the list leaves out the ones of the other reader. None: the alerts of both.
    pub minors: Option<Vec<Uuid>>,
}

impl Default for ItemQuery {
    fn default() -> Self {
        ItemQuery {
            household_id: None,
            profile_ids: None,
            status: Some("open".into()),
            kind: None,
            document_id: None,
            limit: 100,
            offset: 0,
            after: None,
            minors: None,
        }
    }
}

pub async fn list_items(conn: &mut PgConnection, q: &ItemQuery) -> Result<Vec<ReviewItem>> {
    list_items_with_kind_profiles(conn, q, &[]).await
}

/// When a kind has a narrower set of allowed profiles, apply it before pagination.
pub async fn list_items_with_kind_profiles(
    conn: &mut PgConnection,
    q: &ItemQuery,
    profiles_for_kind: &[(&str, &[Uuid])],
) -> Result<Vec<ReviewItem>> {
    let narrowed: Vec<&str> = profiles_for_kind.iter().map(|(kind, _)| *kind).collect();
    let (allowed_kinds, allowed_profiles): (Vec<&str>, Vec<Uuid>) = profiles_for_kind
        .iter()
        .flat_map(|(kind, ids)| ids.iter().map(move |id| (*kind, *id)))
        .unzip();
    Ok(sqlx::query_as(
        "select * from review_item where ($1::uuid is null or household_id = $1) \
         and ($2::uuid[] is null or profile_id = any($2) or profile_id is null) \
         and ($3::text is null or status = $3) and ($4::text is null or kind = $4) \
         and ($5::uuid is null or document_id = $5) \
         and (kind <> all($8::text[]) or exists (select 1 from unnest($9::text[], $10::uuid[]) as a(kind, profile_id) \
           where a.kind = review_item.kind and a.profile_id = review_item.profile_id)) \
         and ($11::timestamptz is null or (created_at, id) > ($11, $12)) \
         and ($13::uuid[] is null or kind <> 'genome_reinterpretation' or coalesce(profile_id = any($13), false) = \
           exists (select 1 from clinvar_alert a where a.item_id = review_item.id and a.minor)) \
         order by created_at, id limit $6 offset $7",
    )
    .bind(q.household_id)
    .bind(&q.profile_ids)
    .bind(q.status.as_deref().filter(|s| !s.is_empty()))
    .bind(q.kind.as_deref().filter(|s| !s.is_empty()))
    .bind(q.document_id)
    .bind(q.limit)
    .bind(q.offset)
    .bind(narrowed)
    .bind(allowed_kinds)
    .bind(allowed_profiles)
    .bind(q.after.map(|(at, _)| at))
    .bind(q.after.map(|(_, id)| id))
    .bind(&q.minors)
    .fetch_all(conn)
    .await?)
}

pub async fn count_open(conn: &mut PgConnection, household_id: Uuid, profile_ids: Option<&[Uuid]>) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "select count(*) from review_item where household_id = $1 and status = 'open' \
         and ($2::uuid[] is null or profile_id = any($2) or profile_id is null)",
    )
    .bind(household_id)
    .bind(profile_ids)
    .fetch_one(conn)
    .await?)
}

pub const MCP_CHANGE_KIND: &str = "mcp_change";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeOp {
    Add,
    Correct,
    Retract,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeTarget {
    pub id: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeDraft {
    pub record_kind: String,
    pub op: ChangeOp,
    pub target: Option<ChangeTarget>,
    pub reason: Option<String>,
    pub fields: Option<Map<String, Value>>,
    #[serde(default)]
    pub based_on: Vec<String>,
}

impl ChangeDraft {
    pub fn validate_shape(&self) -> bool {
        let patch_present = self.fields.as_ref().is_some_and(|f| !f.is_empty());
        let reason_present = self
            .reason
            .as_ref()
            .is_some_and(|r| !r.trim().is_empty() && r.chars().count() <= 500);
        match self.op {
            ChangeOp::Add => self.target.is_none() && patch_present && (self.reason.is_none() || reason_present),
            ChangeOp::Correct => self.target.is_some() && patch_present && reason_present,
            ChangeOp::Retract => self.target.is_some() && self.fields.is_none() && reason_present,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeCheck {
    pub code: String,
    pub severity: String,
}

/// The stored proposal contains the validated patch and prior values needed for review.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpChange {
    pub draft: ChangeDraft,
    pub category: String,
    pub sensitive: bool,
    pub manage: bool,
    pub checks: Vec<ChangeCheck>,
    pub previous_fields: Map<String, Value>,
    /// The values approval stores for fields whose stored value differs from what the draft says or
    /// that the draft changes without naming them (a family change's dates, precisions and death
    /// age after normalization). The review card shows these instead of the draft's own values.
    /// A family change always has it, empty when approval stores no field (a change that only
    /// attaches files); a family change without it was proposed before the server computed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_fields: Option<Map<String, Value>>,
    /// References that the reviewer must still be allowed to open before seeing this change.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_documents: Vec<Uuid>,
    /// Set on every observation correction that changes `fields.note`: the one journal note it
    /// replaces, the note `list_records` showed the proposer. Every other note on the reading
    /// follows the new version. A note change without it predates this record and cannot say
    /// which note it replaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces_note: Option<ReplacedNote>,
    /// The checks of an observation on a date no recorded pregnancy covers, when they differ from
    /// `checks`, which are then those for a covered date. The review card picks one of the two when
    /// it is read (issue 522), always this one for a reviewer without `read:sensitive` for `category`
    /// (issue 432), and never shows this field itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unassessed_checks: Option<Vec<ChangeCheck>>,
}

/// The note a note correction replaces, resolved when the proposal was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplacedNote {
    /// The journal note `list_records` showed, or none when it showed no note.
    pub note: Option<Uuid>,
}

pub fn shows_mcp_change(item: &ReviewItem, perm: &crate::access::Permission) -> bool {
    if item.kind != MCP_CHANGE_KIND || item.profile_id != Some(perm.profile.id) {
        return false;
    }
    let Ok(change) = serde_json::from_value::<McpChange>(item.payload.clone()) else {
        return false;
    };
    let own = perm.own_only();
    own.has(&change.category)
        && (!change.sensitive || own.may_read_sensitive(&change.category))
        && (!change.manage || (own.role == "owner" || (own.role == "guardian" && own.profile.user_id.is_none())))
}

pub async fn mark_mcp_change_accepted(
    conn: &mut PgConnection,
    item: &ReviewItem,
    user_id: Uuid,
    result: &[Uuid],
) -> Result<()> {
    let n = sqlx::query(
        "update review_item set status = 'accepted', decided_by = $1, decided_at = now(), result_ids = $2 \
         where id = $3 and kind = $4 and status = 'open'",
    )
    .bind(user_id)
    .bind(result)
    .bind(item.id)
    .bind(MCP_CHANGE_KIND)
    .execute(conn)
    .await?
    .rows_affected();
    if n != 1 {
        return Err(Error::Review("This proposal is no longer open.".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A held result is dated as its accept stores it: a date-only fact by the date it carries, an
    /// exact one by the date at its own offset, any other by the UTC date.
    #[test]
    fn a_held_result_has_the_date_its_accept_stores() {
        let dated = |at: &str, extra: Value| {
            let mut payload = json!({"observation": {"effective_at": at}});
            if let (Some(payload), Value::Object(extra)) = (payload.as_object_mut(), extra) {
                payload.extend(extra);
            }
            payload_date(&payload).map(|date| date.to_string())
        };
        let is = |date: &str| Some(date.to_string());
        let carried = json!({"effective_precision": "date", "effective_date": "2026-03-02"});
        assert_eq!(dated("2026-03-01T23:00:00Z", carried), is("2026-03-02"));
        let late = "2026-03-02T00:30:00+02:00";
        assert_eq!(dated(late, json!({"effective_precision": "exact"})), is("2026-03-02"));
        assert_eq!(dated(late, json!({})), is("2026-03-01"));
        assert_eq!(payload_date(&json!({"observation": {}})), None);
    }

    /// A FHIR result queued before payloads carried a precision is dated by the time its resource
    /// states, as its accept recovers it, and by the UTC date when the resource states none.
    #[test]
    fn a_held_fhir_result_without_a_precision_has_the_date_its_resource_states() {
        let dated = |fhir: Value| {
            payload_date(&json!({"src": {"kind": "fhir_import"},
                "observation": {"effective_at": "2026-03-01T22:30:00Z", "fhir": fhir}}))
            .map(|date| date.to_string())
        };
        let late = "2026-03-02T00:30:00+02:00";
        assert_eq!(
            dated(json!({"resourceType": "Observation", "effectiveDateTime": late})).as_deref(),
            Some("2026-03-02")
        );
        assert_eq!(
            dated(json!({"resourceType": "Observation", "issued": late})).as_deref(),
            Some("2026-03-01")
        );
    }

    /// #648: the words of the check, or the key of a row that an earlier version held on a page of mixed formats.
    #[test]
    fn a_row_without_a_date_is_known_by_its_check_or_its_key() {
        let row = |ok: bool, detail: &str, key: Value| {
            undated(&json!({
                "observation": {"report_key": key},
                "checks": [{"name": "loinc", "ok": true}, {"name": "dates", "ok": ok, "detail": detail}],
            }))
        };
        let mixed = "the page mixes day-first and month-first dates";
        assert!(row(false, "no collection date found", Value::Null));
        assert!(row(false, mixed, json!("generic:nodate:ab12cd34")));
        assert!(!row(false, mixed, json!("generic:2025-03-11:ab12cd34")));
        // only the place of the day counts
        assert!(!row(false, mixed, json!("nodate:2025-03-11:ab12cd34")));
        assert!(!row(false, mixed, json!("nodate")));
        assert!(!row(false, mixed, Value::Null));
        assert!(!row(true, "", json!("generic:nodate:ab12cd34")));
        assert!(!undated(
            &json!({"observation": {"report_key": "generic:nodate:ab12cd34"}})
        ));
    }

    /// #647: which dates of an unclear order are a guess. `11/03/2025` is one. A value that reads as the
    /// same day in both orders, or in one order only, is not, and neither is the day of the chosen order.
    #[test]
    fn a_date_is_a_guess_only_when_it_can_be_another_day() {
        // rows held before #655 do not say how their date was read
        fn guessed_day(order: &Value, stored: &str, failed: bool) -> bool {
            super::guessed_day(order, stored, failed, None)
        }
        let order = |collected: [Value; 2], reported: [Value; 2]| {
            let [c_day, c_month] = collected;
            let [r_day, r_month] = reported;
            json!({"unclear": true, "chosen": null, "readings": {
                "day_first": {"collected": c_day, "reported": r_day},
                "month_first": {"collected": c_month, "reported": r_month},
            }})
        };
        let none = || [Value::Null, Value::Null];
        let two = || [json!("2025-03-11"), json!("2025-11-03")];
        let same = || [json!("2025-03-11"), json!("2025-03-11")];
        let stored = "2025-03-11T08:15:00+00:00";
        assert!(guessed_day(&order(two(), none()), stored, true));
        assert!(!guessed_day(&order(same(), none()), stored, true));
        assert!(!guessed_day(
            &order([json!("2025-03-11"), Value::Null], none()),
            stored,
            true
        ));
        // the only day that reads is not the one stored
        assert!(guessed_day(
            &order([Value::Null, json!("2025-11-03")], none()),
            stored,
            true
        ));
        // the report date counts only in an order that reads no collection date
        assert!(guessed_day(&order(none(), two()), stored, true));
        assert!(!guessed_day(&order(same(), two()), stored, true));
        let day_first_only = || [json!("2025-03-11"), Value::Null];
        assert!(guessed_day(
            &order(day_first_only(), [Value::Null, json!("2025-03-12")]),
            stored,
            true
        ));
        assert!(!guessed_day(
            &order(day_first_only(), [json!("2025-12-03"), json!("2025-03-11")]),
            stored,
            true
        ));
        // a day is read, but nothing says which days it can be
        assert!(guessed_day(&json!({"unclear": true, "chosen": null}), stored, true));

        let mut chosen = order(two(), none());
        chosen["chosen"] = json!("day_first");
        assert!(!guessed_day(&chosen, stored, true));
        // a row that an earlier version left on the other day
        chosen["chosen"] = json!("month_first");
        assert!(guessed_day(&chosen, stored, true));
        // the same row after its date passed in a first answer, and a row dated by another page
        assert!(guessed_day(&chosen, stored, false));
        assert!(!guessed_day(&chosen, "2025-05-05T00:00:00+00:00", false));
        assert!(!guessed_day(&order(two(), none()), stored, false));
        // the chosen order reads no day, or the document kept no readings: nothing says that the row is wrong
        let mut unread = order(day_first_only(), none());
        unread["chosen"] = json!("month_first");
        assert!(!guessed_day(&unread, stored, true));
        assert!(!guessed_day(
            &json!({"unclear": true, "chosen": "month_first"}),
            stored,
            true
        ));
        let mut clear = order(two(), none());
        clear["unclear"] = json!(false);
        assert!(!guessed_day(&clear, stored, true));
        // a page read later settled the order, and can print other dates too
        clear["read_as"] = json!("day_first");
        assert!(!guessed_day(&clear, stored, true));
        clear["read_as"] = json!("month_first");
        assert!(guessed_day(&clear, stored, true));
        assert!(!guessed_day(&clear, "2025-11-03T08:15:00+00:00", true));
        assert!(guessed_day(&clear, "2025-05-05T00:00:00+00:00", true));
        assert!(!guessed_day(&clear, "2025-05-05T00:00:00+00:00", false));
        assert!(!guessed_day(&Value::Null, stored, true));
    }

    /// #655: a page read later replaced the printed dates of the document, so neither order reads the day of the
    /// row. How the row was read says whether the day is that of the order that was not chosen.
    #[test]
    fn a_day_read_in_the_order_not_chosen_is_a_guess_whatever_is_printed_now() {
        let order = |chosen: Value| {
            json!({"unclear": true, "read_as": "month_first", "chosen": chosen, "readings": {
                "day_first": {"collected": "2025-05-06", "reported": null},
                "month_first": {"collected": "2025-06-05", "reported": null},
            }})
        };
        let chosen = order(json!("month_first"));
        let stored = "2025-03-11T00:00:00+00:00";
        assert!(guessed_day(&chosen, stored, false, Some("day_first")));
        assert!(!guessed_day(&chosen, stored, false, Some("month_first")));
        assert!(!guessed_day(&chosen, stored, false, Some(DATE_CLEAR)));
        assert!(!guessed_day(&chosen, stored, false, None));
        // it has the day of the chosen order already
        let same = "2025-06-05T00:00:00+00:00";
        assert!(!guessed_day(&chosen, same, false, Some("day_first")));
        // a clear date can be the day of the other order
        let other = "2025-05-06T00:00:00+00:00";
        assert!(!guessed_day(&chosen, other, false, Some(DATE_CLEAR)));
        // and so can a day that was read in the chosen order
        assert!(!guessed_day(&chosen, other, false, Some("month_first")));
        assert!(guessed_day(&chosen, other, false, Some("day_first")));
        assert!(guessed_day(&chosen, other, false, None));
        // a check that failed waits, however the date was read
        assert!(guessed_day(&chosen, stored, true, Some(DATE_CLEAR)));
        // nobody chose an order
        let mut settled = order(Value::Null);
        assert!(!guessed_day(&settled, stored, false, Some("day_first")));
        settled["unclear"] = json!(false);
        assert!(!guessed_day(&settled, stored, false, Some("day_first")));

        // a value nobody knows is no value: the question is not skipped
        for unknown in [
            json!("both"),
            json!(""),
            json!(true),
            json!({"clear": true}),
            Value::Null,
        ] {
            let payload = json!({"date_read_in": unknown});
            assert_eq!(date_read_in(&payload), None, "{payload}");
            assert!(guessed_day(&chosen, other, false, date_read_in(&payload)));
        }
        assert_eq!(date_read_in(&json!({})), None);
        assert_eq!(date_read_in(&json!({"date_read_in": "clear"})), Some(DATE_CLEAR));
    }
}
