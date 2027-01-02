//! The ten tools and the one pipeline every call goes through (`mcp/tools/__init__.py`, mcp.md 3,
//! 5, 9):
//!
//! ```text
//! rate bucket -> visible? -> arguments -> profile permission -> tool -> prune hidden facts
//! -> identity mode -> budget fit + cursor -> egress budget -> usage + audit -> CallToolResult
//! ```
//!
//! Tools never check permissions themselves beyond their own extra rules: the pipeline resolves the
//! profile through `core::access::require` and drops any cited fact the caller cannot read.

pub mod activity;
pub mod care_plans;
pub mod change;
pub mod cycle;
pub mod doc_ref;
pub mod documents;
pub mod drug;
pub mod family_records;
pub mod genome;
pub mod genome_comparisons;
pub mod health_log;
pub mod imports;
pub mod notes;
pub mod observations;
pub mod page;
pub mod pending;
pub mod profiles;
pub mod propose;
pub mod pyschema;
pub mod records;
pub mod source;
pub mod status;
pub mod wearables;

use std::collections::{BTreeSet, HashMap};
use std::sync::LazyLock;
use std::time::Duration;

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Offset, TimeZone, Utc};
use ownhealth_core::access::{self, Permission, Principal, ProfileRef, Scopes};
use ownhealth_core::audit::{AuditEvent, AuditRow, hash_arg, is_stored, write_audit_row};
use ownhealth_core::mcp_receipts::lock_token;
use ownhealth_core::{Error, Runtime};
use regex::Regex;
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

use crate::egress::{Admission, Egress, Sealed};
use crate::envelope::{
    self, Fields, ToolError, collect_src_ids, count_facts, dumps, estimate_tokens, query_hash, tokens_of,
};
use crate::gate::{self, GenomeGate, Withheld};
use crate::limits::{self, Limits, Usage};
use crate::redact;
use crate::services::Services;
use crate::v2_contract;

pub const DEFAULT_BUDGET: usize = 4000;
pub const MAX_BUDGET: usize = 15000;

/// The outputSchema of every tool.
pub fn output_schema() -> Value {
    json!({
        "type": "object",
        "required": ["profile", "as_of", "generated_at", "lang", "identity_mode", "data", "withheld", "budget", "notice"],
        "properties": {
            "profile": {"type": ["string", "null"]},
            "as_of": {"type": "string"},
            "generated_at": {"type": "string"},
            "lang": {"enum": ["es", "en"]},
            "identity_mode": {"enum": ["full", "pseudonymous", "minimal"]},
            "data": {"type": "object"},
            "evidence": {"type": "array"},
            "limitations": {"type": "array"},
            "not_assessed": {"type": "array"},
            "withheld": {
                "type": "object",
                "required": ["sensitive", "by_scope", "minor_rule"],
                "properties": {
                    "sensitive": {"type": "integer"},
                    "by_scope": {"type": "array", "items": {"type": "string"}},
                    "minor_rule": {"type": "integer"},
                    // search_observations and get_trend, only when a provider's terms left days out
                    "vendor_terms": {"type": "integer"},
                },
            },
            "db_versions": {"type": "object"},
            "next_cursor": {"type": ["string", "null"]},
            "budget": {
                "type": "object",
                "required": ["tokens_est", "truncated"],
                "properties": {"tokens_est": {"type": "integer"}, "truncated": {"type": "boolean"}},
            },
            "notice": {"type": "string"},
        },
    })
}

const DENIED_CODES: [&str; 9] = [
    "page_cap",
    "page_withheld",
    "profile_not_granted",
    "scope_missing",
    "rate_limited",
    "egress_budget_exhausted",
    "genome_lookup_cap",
    "propose_cap",
    "unknown",
];

// ------------------------------------------------------------------ types ----

/// What a tool can fail with: a tool error the agent sees, or a core error the pipeline maps.
#[derive(Debug)]
pub enum Fail {
    /// Boxed: a ToolError is large, and every tool returns this on its error path.
    Tool(Box<ToolError>),
    Core(Error),
}

impl From<ToolError> for Fail {
    fn from(e: ToolError) -> Self {
        Fail::Tool(Box::new(e))
    }
}

impl From<Error> for Fail {
    fn from(e: Error) -> Self {
        Fail::Core(e)
    }
}

impl From<sqlx::Error> for Fail {
    fn from(e: sqlx::Error) -> Self {
        Fail::Core(Error::Db(e))
    }
}

pub type ToolResult<T> = Result<T, Fail>;

/// A last rewrite of a tool's data after the budget fit (get_trend sorts its points back).
pub type Finalize = fn(Map<String, Value>) -> Map<String, Value>;

#[derive(Debug, Clone, PartialEq)]
pub struct AsOf {
    /// The date rules and status use.
    pub day: NaiveDate,
    /// Cutoff for lists; None is the current view (the pipeline pins it to the database clock).
    pub at: Option<DateTime<FixedOffset>>,
    /// What the envelope shows.
    pub label: String,
}

impl AsOf {
    pub fn at_utc(&self) -> Option<DateTime<Utc>> {
        self.at.map(|a| a.with_timezone(&Utc))
    }
}

/// One call's context: the transaction, the caller and the parsed common arguments.
pub struct Call<'c> {
    pub conn: &'c mut PgConnection,
    pub rt: &'c Runtime,
    pub svc: &'c dyn Services,
    pub principal: &'c Principal,
    pub perm: Option<Permission>,
    pub args: Map<String, Value>,
    pub as_of: AsOf,
    pub lang: String,
    pub units: String,
    pub mode: String,
    pub offset: usize,
    pub inner_cursor: Option<Value>,
    pub usage: Usage,
    pub limits: Limits,
    pub tool: String,
    /// The profile household's age of majority (`access::majority`), read once per call.
    pub majority: i32,
    /// The household's shared family history this call reads at: captured for a current read,
    /// carried by a v2 cursor to its later pages. None for an explicit `as_of`.
    pub family_history: Option<ownhealth_core::family::shared::History>,
    /// The whole state of the profile's day, when the answer was made from it: stored with the audit row.
    pub state: Option<DayState>,
}

/// The state of a profile's day, and when the one that was there at the read had been stored.
pub struct DayState {
    pub profile: Uuid,
    pub body: Value,
    pub stored_at: Option<DateTime<Utc>>,
}

impl DayState {
    /// Take it before the usage row, as every other lock.
    pub(crate) async fn store(&self, conn: &mut PgConnection, svc: &dyn Services) -> Result<(), Error> {
        svc.store_state(conn, self.profile, &self.body, self.stored_at).await
    }
}

impl Call<'_> {
    /// For a tool that reads the store by whole days: when the caller's `as_of` names a time, the
    /// limitation that says the time was not applied, so the answer never claims a snapshot of that
    /// instant it did not take.
    pub fn day_precision_limitation(&self) -> Option<Value> {
        self.arg_str("as_of")
            .is_some_and(|a| a.contains('T') || a.contains(' '))
            .then(|| {
                json!(
                    "This answer is read for the whole as_of day: the time in as_of is not applied, so \
                     data recorded later that day can be included."
                )
            })
    }

    /// The instant at which the source rule asks whether a genome finding is withdrawn: the one the answer read the
    /// store as of. A tool that reads whole days reads the genome at the end of the `as_of` day, so its sources are
    /// judged there too. Judged at the exact time, a result withdrawn then and restored later that day lost its row,
    /// while a sentence or a hash made from it stayed (#623, #628). Who may read what is judged as of now.
    pub fn withdrawn_at(&self) -> Option<DateTime<Utc>> {
        if [status::SPEC.name, drug::SPEC.name].contains(&self.tool.as_str()) {
            return ownhealth_genome::findings::as_of_bound(Some(self.as_of.day));
        }
        self.as_of.at_utc()
    }

    pub fn perm(&self) -> ToolResult<&Permission> {
        self.perm
            .as_ref()
            .ok_or_else(|| Fail::Core(Error::Invalid("tool called without a profile".into())))
    }

    pub fn profile_id(&self) -> ToolResult<Uuid> {
        Ok(self.perm()?.profile.id)
    }

    pub fn scopes(&self) -> Scopes {
        self.perm.as_ref().map(|p| p.scopes.clone()).unwrap_or_default()
    }

    pub fn has(&self, scope: &str) -> bool {
        self.perm.as_ref().is_some_and(|p| p.has(scope))
    }

    pub fn gate(&self) -> ToolResult<GenomeGate> {
        Ok(gate::genome_gate(self.perm()?, access::today(), self.majority))
    }

    pub fn arg_str(&self, key: &str) -> Option<&str> {
        self.args.get(key).and_then(Value::as_str)
    }
}

/// State for a page of already visible rows in domain sort order.
pub struct Keyset {
    pub more: bool,
    pub key: fn(&Value) -> Value,
}

/// What a tool returns; the pipeline turns it into the envelope.
pub struct Answer {
    pub data: Map<String, Value>,
    /// Key in data of the list the budget may cut and the cursor resumes.
    pub pageable: Option<&'static str>,
    /// V2 resumes from the last visible sort key, including when the budget cuts a page.
    pub keyset: Option<Keyset>,
    pub audit_profile_handles: Vec<(String, Uuid)>,
    pub audit_record_handles: Vec<(String, Uuid)>,
    /// Tokens for structuredContent plus the text block.
    pub budget: usize,
    /// get_health_status: the whole structuredContent under 2 KB.
    pub max_bytes: Option<usize>,
    pub limitations: Vec<Value>,
    pub not_assessed: Vec<Value>,
    pub evidence: Vec<Value>,
    pub db_versions: Map<String, Value>,
    pub withheld: Option<Value>,
    pub notice: Option<String>,
    /// Extra usage: lookups, proposals.
    pub counters: Usage,
    /// A cursor of the backing service, wrapped in ours.
    pub inner_next_cursor: Option<Value>,
    /// Reorder after the cut (trend points ascending).
    pub finalize: Option<Finalize>,
    /// For tools that are not profile-bound.
    pub profile_slug: Option<String>,
    pub audit_profile_id: Option<Uuid>,
    pub prune: bool,
    /// What the call read, for the audit row (`get_document_page`: `("document", [id])`), so the
    /// review queue can show what was in the agent's context.
    pub audit_resources: Option<(&'static str, Vec<String>)>,
    /// Content blocks after the text block (`get_document_page`: the page image). Not counted in the
    /// byte budget: the page cap limits them.
    pub extra_content: Vec<Value>,
    /// Whether the finished data contains document text. Set this for new tools returning quotes.
    pub document_text: Option<fn(&Value) -> bool>,
}

impl Answer {
    pub fn new(data: Map<String, Value>) -> Answer {
        Answer {
            data,
            pageable: None,
            keyset: None,
            audit_profile_handles: Vec::new(),
            audit_record_handles: Vec::new(),
            budget: DEFAULT_BUDGET,
            max_bytes: None,
            limitations: Vec::new(),
            not_assessed: Vec::new(),
            evidence: Vec::new(),
            db_versions: Map::new(),
            withheld: None,
            notice: None,
            counters: Usage::default(),
            inner_next_cursor: None,
            finalize: None,
            profile_slug: None,
            audit_profile_id: None,
            prune: true,
            audit_resources: None,
            extra_content: Vec::new(),
            document_text: None,
        }
    }
}

pub struct ToolSpec {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub input_schema: fn() -> Value,
    /// Listed and callable with any one of these...
    pub any_scope: &'static [&'static str],
    /// ...and every one of these.
    pub all_scopes: &'static [&'static str],
    pub profile_bound: bool,
    pub read_only: bool,
}

impl ToolSpec {
    pub fn visible(&self, scopes: &Scopes) -> bool {
        self.any_scope.iter().any(|s| scopes.contains(*s)) && self.all_scopes.iter().all(|s| scopes.contains(*s))
    }

    pub fn is_v2(&self) -> bool {
        V2_REGISTRY.iter().any(|s| s.name == self.name)
    }

    /// The reads that put a day's value beside the imports it came from, or leave days out because of theirs:
    /// all their data comes from one state of the store ([`Work::in_one_state`]).
    fn reads_one_state(&self) -> bool {
        [
            wearables::SPEC.name,
            observations::SEARCH_SPEC.name,
            observations::TREND_SPEC.name,
            profiles::SPEC.name,
            status::SPEC.name,
        ]
        .contains(&self.name)
    }

    /// The tools/list entry.
    pub fn as_mcp(&self) -> Value {
        let mut output = output_schema();
        if self.name == profiles::SPEC.name {
            output["properties"]["data"] = profiles::data_schema();
        } else if self.name == records::SPEC.name {
            output["properties"]["data"] = records::data_schema();
        } else if self.name == change::SPEC.name {
            output["properties"]["data"] = change::data_schema();
        } else if self.name == activity::SPEC.name {
            output["properties"]["data"] = activity::data_schema();
        } else if self.name == wearables::SPEC.name {
            output["properties"]["data"] = wearables::data_schema();
        } else if self.name == genome_comparisons::SPEC.name {
            output["properties"]["data"] = genome_comparisons::data_schema();
        } else if self.name == family_records::SPEC.name {
            output["properties"]["data"] = family_records::data_schema();
        } else if self.name == cycle::LIST_SPEC.name {
            output["properties"]["data"] = cycle::list_data_schema();
        } else if self.name == cycle::HISTORY_SPEC.name {
            output["properties"]["data"] = cycle::history_data_schema();
        } else if self.name == genome::FINDINGS_SPEC.name {
            for count in ["sensitive", "minor_rule"] {
                output["properties"]["withheld"]["properties"][count] =
                    json!({"anyOf": [{"type": "integer"}, {"const": gate::NOT_TOLD}]});
            }
        }
        json!({
            "name": self.name,
            "title": self.title,
            "description": self.description,
            "inputSchema": (self.input_schema)(),
            "outputSchema": output,
            "annotations": {
                "title": self.title,
                "readOnlyHint": self.read_only,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false,
            },
        })
    }
}

/// Every tool, sorted by name (tools/list order).
pub static REGISTRY: [&ToolSpec; 28] = [
    &imports::APPEND,
    &imports::BEGIN,
    &imports::CANCEL,
    &drug::SPEC,
    &cycle::HISTORY_SPEC,
    &page::SPEC,
    &family_records::SPEC,
    &genome::FINDINGS_SPEC,
    &status::SPEC,
    &imports::STATUS,
    &notes::GET_SPEC,
    &source::SPEC,
    &activity::SPEC,
    &observations::TREND_SPEC,
    &wearables::SPEC,
    &notes::DIRECTIVES_SPEC,
    &cycle::LIST_SPEC,
    &documents::SPEC,
    &genome_comparisons::SPEC,
    &notes::LIST_SPEC,
    &pending::SPEC,
    &profiles::SPEC,
    &records::SPEC,
    &genome::LOOKUP_SPEC,
    &propose::SPEC,
    &change::SPEC,
    &observations::SEARCH_SPEC,
    &imports::SUBMIT,
];

const V2_REGISTRY: &[&ToolSpec] = &[
    &documents::SPEC,
    &imports::APPEND,
    &imports::BEGIN,
    &imports::CANCEL,
    &imports::STATUS,
    &imports::SUBMIT,
    &profiles::SPEC,
    &records::SPEC,
    &change::SPEC,
    &activity::SPEC,
    &wearables::SPEC,
    &genome_comparisons::SPEC,
    &family_records::SPEC,
    &cycle::LIST_SPEC,
    &cycle::HISTORY_SPEC,
    &notes::LIST_SPEC,
    &notes::GET_SPEC,
    &notes::DIRECTIVES_SPEC,
];

pub fn spec(name: &str) -> Option<&'static ToolSpec> {
    REGISTRY.iter().copied().find(|s| s.name == name)
}

#[allow(clippy::expect_used)] // the schemas are literals checked by the tests
static VALIDATORS: LazyLock<HashMap<&'static str, jsonschema::Validator>> = LazyLock::new(|| {
    REGISTRY
        .iter()
        .map(|s| {
            let v = jsonschema::options()
                .should_validate_formats(false)
                .build(&(s.input_schema)())
                .expect("tool input schema compiles");
            (s.name, v)
        })
        .collect()
});

async fn run_tool(call: &mut Call<'_>) -> ToolResult<Answer> {
    match call.tool.as_str() {
        "get_import_status" => imports::status(call).await,
        "list_documents" => documents::list(call).await,
        "check_drug" => drug::check_drug(call).await,
        "get_cycle_history" => cycle::get_cycle_history(call).await,
        "get_document_page" => page::get_document_page(call).await,
        "get_family_history" => family_records::get_family_history(call).await,
        "get_genome_findings" => genome::get_genome_findings(call).await,
        "get_health_status" => status::get_health_status(call).await,
        "get_note" => notes::get_note(call).await,
        "get_source" => source::get_source(call).await,
        "get_timeline" => activity::get_timeline(call).await,
        "get_trend" => observations::get_trend(call).await,
        "get_wearables" => wearables::get_wearables(call).await,
        "list_care_directives" => notes::list_care_directives(call).await,
        "list_cycle_entries" => cycle::list_cycle_entries(call).await,
        "list_genome_comparisons" => genome_comparisons::list_genome_comparisons(call).await,
        "list_notes" => notes::list_notes(call).await,
        "list_pending_documents" => pending::list_pending_documents(call).await,
        "list_profiles" => profiles::list_profiles(call).await,
        "list_records" => records::list_records(call).await,
        "lookup_variant" => genome::lookup_variant(call).await,
        "propose" => propose::propose(call).await,
        "propose_change" => change::propose_change(call).await,
        "search_observations" => observations::search_observations(call).await,
        other => Err(ToolError::fix(
            "bad_input",
            format!("Unknown tool '{other}'."),
            "Call tools/list for the tools this token has.",
        )
        .into()),
    }
}

// ----------------------------------------------------------------- helpers ----

/// Python's `datetime.fromisoformat` for the forms an agent sends: a date, then `T` or a space, a
/// time of 2 to 6 parts with an optional fraction, and an optional `Z` or offset. Naive is UTC.
pub fn parse_iso_datetime(value: &str) -> Option<DateTime<FixedOffset>> {
    let v = value.replace('Z', "+00:00");
    if v.len() < 10 || !v.is_char_boundary(10) {
        return None;
    }
    let date = parse_iso_date(&v[..10])?;
    let rest = &v[10..];
    if rest.is_empty() {
        return Some(Utc.fix().from_utc_datetime(&date.and_time(NaiveTime::MIN)));
    }
    let mut it = rest.chars();
    it.next()?;
    let rest = it.as_str();
    let (time_s, offset) = match rest.find(['+', '-']) {
        Some(i) => (&rest[..i], Some(&rest[i..])),
        None => (rest, None),
    };
    let time = ["%H:%M:%S%.f", "%H:%M:%S", "%H:%M", "%H%M%S", "%H%M"]
        .iter()
        .find_map(|f| NaiveTime::parse_from_str(time_s, f).ok())
        .or_else(|| {
            (time_s.len() == 2)
                .then(|| {
                    time_s
                        .parse::<u32>()
                        .ok()
                        .and_then(|h| NaiveTime::from_hms_opt(h, 0, 0))
                })
                .flatten()
        })?;
    let naive = NaiveDateTime::new(date, time);
    let tz = match offset {
        None => Utc.fix(),
        Some(o) => {
            let sign = if o.starts_with('-') { -1 } else { 1 };
            let digits: String = o[1..].chars().filter(char::is_ascii_digit).collect();
            if !matches!(digits.len(), 2 | 4 | 6) {
                return None;
            }
            let h: i32 = digits[..2].parse().ok()?;
            let m: i32 = digits.get(2..4).map_or(Ok(0), str::parse).ok()?;
            let s: i32 = digits.get(4..6).map_or(Ok(0), str::parse).ok()?;
            FixedOffset::east_opt(sign * (h * 3600 + m * 60 + s))?
        }
    };
    tz.from_local_datetime(&naive).single()
}

/// Python's `date.fromisoformat`: `YYYY-MM-DD` or `YYYYMMDD`, zero-padded.
pub fn parse_iso_date(value: &str) -> Option<NaiveDate> {
    let b = value.as_bytes();
    let ok = match b.len() {
        10 => b.iter().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        }),
        8 => b.iter().all(u8::is_ascii_digit),
        _ => false,
    };
    if !ok {
        return None;
    }
    NaiveDate::parse_from_str(value, if b.len() == 10 { "%Y-%m-%d" } else { "%Y%m%d" }).ok()
}

/// `datetime.combine(d, time.max, UTC)`.
pub fn end_of_day(d: NaiveDate) -> DateTime<FixedOffset> {
    let t = NaiveTime::from_hms_micro_opt(23, 59, 59, 999_999).unwrap_or(NaiveTime::MIN);
    Utc.fix().from_utc_datetime(&d.and_time(t))
}

pub fn start_of_day(d: NaiveDate) -> DateTime<FixedOffset> {
    Utc.fix().from_utc_datetime(&d.and_time(NaiveTime::MIN))
}

pub fn parse_as_of(value: Option<&str>) -> ToolResult<AsOf> {
    let Some(value) = value.filter(|v| !v.is_empty()) else {
        // the day every minor check uses, so the agent's state agrees with the app's on a birthday
        let d = access::today();
        return Ok(AsOf {
            day: d,
            at: None,
            label: d.format("%Y-%m-%d").to_string(),
        });
    };
    let bad = || {
        ToolError::fix(
            "bad_input",
            format!("as_of '{value}' is not an ISO date."),
            "Use YYYY-MM-DD.",
        )
    };
    if value.contains('T') || value.contains(' ') {
        let dt = parse_iso_datetime(value).ok_or_else(bad)?;
        return Ok(AsOf {
            day: dt.date_naive(),
            at: Some(dt),
            label: value.to_string(),
        });
    }
    let d = parse_iso_date(value).ok_or_else(bad)?;
    Ok(AsOf {
        day: d,
        at: Some(end_of_day(d)),
        label: value.to_string(),
    })
}

/// The age of majority for the call's profile; a call with no profile reads the environment's.
pub async fn majority_of(conn: &mut PgConnection, perm: Option<&Permission>) -> Result<i32, Error> {
    match perm {
        Some(p) => access::majority(conn, p.profile.household_id).await,
        None => Ok(access::env_majority()),
    }
}

/// The database's clock: `recorded_at` comes from it, so a cutoff must too.
pub async fn db_now(conn: &mut PgConnection) -> ToolResult<DateTime<FixedOffset>> {
    let now: DateTime<Utc> = sqlx::query_scalar("select now()").fetch_one(conn).await?;
    Ok(now.fixed_offset())
}

/// The cutoff of the current view: the database's clock, or the newest `recorded_at`,
/// `superseded_at` or `linked_at` already committed when that is later (`stamp_floor`, migration
/// 1840). The clock alone is not enough. It can step back: an NTP correction, or a VM guest agent
/// that resyncs a drifting clock. A write stamped just before the step and committed then carries a
/// stamp later than every `now()` read for a while after it, so a cutoff of `now()` drops a row
/// this read can already see. The floor is read before the data, so every row it counts is
/// visible to the read; a write that commits after it is a later write, as it was before.
pub async fn current_cutoff(conn: &mut PgConnection) -> ToolResult<DateTime<FixedOffset>> {
    let at: DateTime<Utc> = sqlx::query_scalar("select greatest(now(), (select max(newest) from stamp_floor))")
        .fetch_one(conn)
        .await?;
    Ok(at.fixed_offset())
}

/// The latest cutoff `at` or earlier that no cycle write still in flight on `profile_id` can fall
/// before: just before the start of the oldest transaction of this database holding the shared
/// per-profile cycle-write advisory lock, when that is earlier. Every cycle writer takes that lock
/// before stamping `recorded_at`, `superseded_at`, or `linked_at` with `clock_timestamp()`, so a
/// cycle writer not yet visible in `pg_locks` stamps later than the cutoff and unrelated readers,
/// unrelated writers, or cycle writers on other profiles never hold it back.
pub async fn committed_cutoff(
    conn: &mut PgConnection,
    profile_id: Uuid,
    at: DateTime<FixedOffset>,
) -> ToolResult<DateTime<FixedOffset>> {
    writers_cutoff(
        conn,
        ownhealth_core::cycle_history::CYCLE_WRITE_LOCK_CLASSID,
        profile_id,
        at,
    )
    .await
}

/// The latest cutoff `at` or earlier that no writer in flight on `profile_id` under the per-profile
/// shared advisory lock `classid` can fall before (see [`committed_cutoff`]).
async fn writers_cutoff(
    conn: &mut PgConnection,
    classid: i32,
    profile_id: Uuid,
    at: DateTime<FixedOffset>,
) -> ToolResult<DateTime<FixedOffset>> {
    let writer: Option<DateTime<Utc>> = sqlx::query_scalar(
        "select min(a.xact_start) \
         from pg_stat_activity a \
         join pg_locks l on l.pid = a.pid \
         where a.datname = current_database() \
           and a.pid <> pg_backend_pid() \
           and l.database = (select oid from pg_database where datname = current_database()) \
           and l.locktype = 'advisory' \
           and l.classid = $1::oid \
           and l.objid = pg_catalog.hashtext($2::text)::oid \
           and l.objsubid = 2 \
           and l.granted",
    )
    .bind(classid)
    .bind(profile_id)
    .fetch_one(conn)
    .await?;
    Ok(
        match writer.map(|w| (w - chrono::Duration::microseconds(1)).fixed_offset()) {
            Some(before) if before < at => before,
            _ => at,
        },
    )
}

/// What this token can reach on at least one of its profiles. Tool discovery checks each separately.
pub async fn union_scopes(conn: &mut PgConnection, principal: &Principal) -> Result<Scopes, Error> {
    let mut out = Scopes::new();
    for perm in access::accessible_profiles(conn, principal).await? {
        out.extend(perm.scopes);
    }
    Ok(out)
}

#[allow(clippy::unwrap_used)]
// The pattern is a source literal.
static SAFE_ARG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_:.\-*/>+]{1,64}\n?$").unwrap());
const HASHED_ARGS: [&str; 4] = ["query", "drug", "payload", "text"];
const OMITTED_ARGS: [&str; 1] = ["cursor"];

fn chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Codes and ids only; free text hashed (mcp.md 9.5).
pub fn args_summary(args: &Map<String, Value>) -> String {
    let mut keys: Vec<&String> = args.keys().collect();
    keys.sort();
    let mut parts = Vec::new();
    for k in keys {
        let v = &args[k];
        if OMITTED_ARGS.contains(&k.as_str()) || v.is_null() {
            continue;
        }
        match v {
            Value::Bool(b) => parts.push(format!("{k}={}", if *b { "True" } else { "False" })),
            Value::Number(n) => parts.push(format!("{k}={}", envelope::py_number(n))),
            Value::String(s) if !HASHED_ARGS.contains(&k.as_str()) => {
                if SAFE_ARG.is_match(s) {
                    parts.push(format!("{k}={s}"));
                } else {
                    parts.push(format!("{k}={}", hash_arg(s)));
                }
            }
            Value::String(s) => parts.push(format!("{k}={}", hash_arg(s))),
            Value::Array(a) if a.iter().all(|x| x.as_str().is_some_and(|s| SAFE_ARG.is_match(s))) => {
                let joined: Vec<&str> = a.iter().filter_map(Value::as_str).collect();
                parts.push(format!("{k}={}", chars(&joined.join(","), 200)));
            }
            other => parts.push(format!("{k}={}", hash_arg(&dumps(other)))),
        }
    }
    chars(&parts.join(" "), 1000)
}

pub async fn household_names(conn: &mut PgConnection, household_id: Option<Uuid>) -> Result<Vec<String>, Error> {
    let rows: Vec<String> = sqlx::query_scalar(
        "select display_name from app_user where household_id = $1 \
         union select display_name from profile where household_id = $1",
    )
    .bind(household_id)
    .fetch_all(conn)
    .await?;
    Ok(redact::name_dictionary(&rows))
}

/// The HTTP request behind a call: protocol version, client address, user agent.
#[derive(Debug, Clone, Default)]
pub struct Meta {
    pub protocol_version: Option<String>,
    pub ip: Option<String>,
    pub user_agent: Option<String>,
}

pub fn token_event(principal: &Principal, meta: &Meta, action: String) -> AuditEvent {
    let mut e = AuditEvent::new("token", "mcp", &action);
    e.actor_id = principal.user_id;
    e.token_id = principal.token_id;
    e.client = principal.token_label.clone();
    e.protocol_version = meta.protocol_version.clone();
    e.ip = meta.ip.clone();
    e
}

fn tool_event(principal: &Principal, name: &str, meta: &Meta) -> AuditEvent {
    let mut e = token_event(principal, meta, format!("tools/call:{name}"));
    e.tool = Some(name.to_string());
    e.user_agent = meta
        .user_agent
        .as_deref()
        .map(|u| chars(u, 200))
        .filter(|u| !u.is_empty());
    e
}

pub fn access_error(e: Error) -> Fail {
    match e {
        Error::AccessDenied { code, message, allowed }
            if code == "profile_not_granted" || code == "profile_required" =>
        {
            let list = if allowed.is_empty() {
                "none".to_string()
            } else {
                allowed.join(", ")
            };
            ToolError::fix("profile_not_granted", message, format!("Use one of: {list}."))
                .with("allowed", json!(allowed))
                .into()
        }
        Error::AccessDenied { message, .. } => ToolError::fix(
            "scope_missing",
            message,
            "Ask the profile's owner for a token with that scope.",
        )
        .into(),
        other => Fail::Core(other),
    }
}

/// A v1 call's profile in minimal mode ([`v2_contract::by_handle_only`]): the token's default or
/// own profile when the input names none or `me`; any other name (a slug, a uuid) meets
/// [`v2_contract::profile_refusal_by_handle`] without a lookup, so a granted first name and an
/// unknown one get the same answer. A handle never reaches here (`run` resolves it as v2 does).
async fn v1_profile_by_handle(
    conn: &mut PgConnection,
    principal: &Principal,
    secret: &str,
    name: Option<&str>,
) -> ToolResult<Permission> {
    let resolved = match name {
        None | Some("" | "me") => access::require(&mut *conn, principal, ProfileRef::from(name), None, None).await,
        Some(_) => Err(Error::access_denied(
            v2_contract::PROFILE_NOT_GRANTED,
            v2_contract::PROFILE_UNAVAILABLE,
        )),
    };
    match resolved {
        Ok(p) => Ok(p),
        Err(Error::AccessDenied { code, message, .. })
            if code == v2_contract::PROFILE_NOT_GRANTED || code == "profile_required" =>
        {
            let message = if code == "profile_required" {
                message.as_str()
            } else {
                v2_contract::PROFILE_UNAVAILABLE
            };
            Err(
                v2_contract::profile_refusal_by_handle(&mut *conn, principal, secret, message)
                    .await?
                    .into(),
            )
        }
        Err(e) => Err(access_error(e)),
    }
}

/// A core error as the tool error the agent sees.
pub fn tool_error_of(f: Fail, tool: &str) -> ToolError {
    match f {
        Fail::Tool(t) => *t,
        Fail::Core(e @ Error::AccessDenied { .. }) => match access_error(e) {
            Fail::Tool(t) => *t,
            Fail::Core(_) => internal(),
        },
        // a model whose end is before its start, refused below the tool: name the two fields
        Fail::Core(Error::DateRange { start, end }) => crate::v2_contract::date_range(start, end),
        // a newer version upgraded the database while this server ran: the change rolled back whole, and
        // the same call here is refused again
        Fail::Core(e @ Error::SchemaNewer(_)) => {
            tracing::error!(error = %e, "tool {tool}: a write was refused");
            ToolError::fix(
                "schema_newer",
                "A newer version of OwnHealth has updated the database, so this server saved nothing.",
                "Do not try again: the server's administrator must start the current version.",
            )
        }
        Fail::Core(e) => {
            tracing::error!(error = %e, "tool {tool} failed");
            internal()
        }
    }
}

fn internal() -> ToolError {
    ToolError::fix(
        "internal_error",
        "OwnHealth could not answer this call.",
        "Try again or report it.",
    )
}

/// A call that writes whose last commit got no answer, and nobody can be asked whether it is stored. It names
/// nothing of the call. A receipt belongs to the token, the tool, the profile and the request_id, so the same call
/// finds it only when it names its profile itself. A transfer can be cancelled twice. Every other call could queue
/// its proposal again.
fn outcome_unknown(name: &str, args: &Map<String, Value>) -> ToolError {
    let has_receipt = args.get("request_id").is_some_and(Value::is_string) && names_its_profile(args);
    let repeatable = name == imports::CANCEL.name || has_receipt;
    ToolError::fix(
        "outcome_unknown",
        "The database stopped answering, so OwnHealth does not know whether this call was saved.",
        if repeatable {
            "Send the same call again with the same token, profile and arguments: it is not saved twice. Before any \
             other try, ask the person to check Import & review."
        } else {
            "Ask the person to check Import & review before you send it again."
        },
    )
}

/// Whether the call means the same person each time. Without a profile, and with `me`, the token's own or default
/// profile decides, and that can be another person by the next call.
fn names_its_profile(args: &Map<String, Value>) -> bool {
    args.get("profile")
        .and_then(Value::as_str)
        .is_some_and(|profile| !matches!(profile, "" | "me"))
}

pub const SESSION_REPORT_SETTING: &str = "mcp_session_report";

/// Missing consent is off. When a row exists, keep a concurrent consent change ordered with the
/// audit write or report read that uses it.
pub async fn session_report_enabled(conn: &mut PgConnection, household_id: Option<Uuid>) -> Result<bool, Error> {
    let Some(household_id) = household_id else {
        return Ok(false);
    };
    Ok(sqlx::query_scalar(
        "select value = 'true'::jsonb from household_setting where household_id = $1 and key = $2 for share",
    )
    .bind(household_id)
    .bind(SESSION_REPORT_SETTING)
    .fetch_optional(conn)
    .await?
    .unwrap_or(false))
}

/// The arguments the tool's input schema names. An unknown tool names none.
fn schema_args(spec: Option<&ToolSpec>, args: &Map<String, Value>) -> Map<String, Value> {
    let schema = spec.map(|s| (s.input_schema)());
    let known = schema
        .as_ref()
        .and_then(|s| s.get("properties"))
        .and_then(Value::as_object);
    args.iter()
        .filter(|(k, _)| known.is_some_and(|p| p.contains_key(k.as_str())))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

pub(crate) fn v2_call(spec: Option<&ToolSpec>, args: &Map<String, Value>) -> bool {
    spec.is_some_and(|s| {
        s.is_v2()
            || (s.profile_bound
                && args
                    .get("profile")
                    .and_then(Value::as_str)
                    .is_some_and(v2_contract::is_profile_handle))
            || (s.name == "get_source"
                && args
                    .get("src_id")
                    .and_then(Value::as_str)
                    .is_some_and(source::is_profile_source))
    })
}

/// Write the audit row of a call and return it.
async fn write_tool_audit(
    conn: &mut PgConnection,
    mut event: AuditEvent,
    principal: &Principal,
    spec: Option<&ToolSpec>,
    args: &Map<String, Value>,
    not_assessed: usize,
) -> Result<AuditRow, Error> {
    let report = session_report_enabled(conn, principal.household_id).await?;
    if report {
        event.not_assessed_n = Some(i32::try_from(not_assessed).unwrap_or(i32::MAX));
        event.arg_bytes = Some(i32::try_from(serde_json::to_vec(args)?.len()).unwrap_or(i32::MAX));
    }
    if v2_call(spec, args) {
        event.client = None;
        event.user_agent = None;
        let known = v2_contract::canonical(Value::Object(schema_args(spec, args)));
        let hash = hash_arg(&dumps(&known));
        event.args_summary = Some(match event.args_summary.take() {
            Some(detail) => format!("{hash} {detail}"),
            None => hash,
        });
    } else if report {
        // Opted-in rows keep the audit detail (codes and ids, free text hashed), so the log still
        // says which profile a refused call named. A key the tool's schema does not name is caller
        // text, and so is the user agent: both stay out. The client is the token's own label.
        event.args_summary = Some(args_summary(&schema_args(spec, args)));
        event.user_agent = None;
    } else {
        event.args_summary = Some(args_summary(args));
    }
    write_audit_row(conn, &event).await
}

// ---------------------------------------------------------------- pipeline ----

/// How long a call whose last commit failed looks for what became of it, with the wait for a connection. The database
/// may be away, or keep a connection open and answer nothing on it.
const LOST_COMMIT_LIMIT: Duration = Duration::from_secs(10);

/// How long that call waits for its own transaction to end. A commit that the database still carries out ends well
/// within this time. A transaction that stays open longer has lost its server, and the database can take hours to
/// notice. A little less than [`LOST_COMMIT_LIMIT`], so the wait ends in the database too: a query that only this
/// process gave up would go on there.
const LOST_COMMIT_WAIT: &str = "set local lock_timeout = '9s'";

/// Count a call or a read that gave no answer. `row` is the audit row of one whose last commit failed, and `tool` its
/// tool, None for a read: the last value tells whether that row is stored, and with it the whole call. The one before
/// it is false when the token is gone. With a `row` it ends within [`LOST_COMMIT_LIMIT`].
pub(crate) async fn count_or_find(
    rt: &Runtime,
    token_id: Uuid,
    day: NaiveDate,
    tool: Option<&str>,
    row: Option<AuditRow>,
) -> Result<(Transaction<'static, Postgres>, bool, bool), Error> {
    let Some(row) = row else {
        let mut tx = rt.pool.begin().await?;
        let counted = limits::count_refused(&mut tx, token_id, day).await?;
        return Ok((tx, counted, false));
    };
    let find = async {
        let mut conn = rt.pool.acquire().await?;
        // The pool asks a connection that comes back whether it still works, and waits for the answer without an end.
        // This one may never answer, and would keep its place in the pool.
        conn.close_on_drop();
        let mut tx: Transaction<'static, Postgres> = Transaction::begin(conn, None).await?;
        // Count first, then ask. The call's own transaction may still run in the database, and it holds the usage
        // row of this token and day. The count waits for that row, so it returns only when that transaction is over,
        // and the answer cannot change any more. A deleted token is no exception: its usage row goes with it, so the
        // deletion waited too. When the wait runs out, nothing is known of the call.
        sqlx::query(LOST_COMMIT_WAIT).execute(&mut *tx).await?;
        let counted = limits::count_refused(&mut tx, token_id, day).await?;
        sqlx::query("reset lock_timeout").execute(&mut *tx).await?;
        let stored = is_stored(&mut tx, row, token_id, tool).await?;
        Ok::<_, Error>((tx, counted, stored))
    };
    tokio::time::timeout(LOST_COMMIT_LIMIT, find)
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "the database does not answer"))?
}

/// Run one tools/call and return the CallToolResult as JSON.
pub async fn execute(
    rt: &Runtime,
    svc: &dyn Services,
    name: &str,
    args: Map<String, Value>,
    principal: &Principal,
    meta: &Meta,
) -> Result<Sealed, Error> {
    let token_id = principal.token_id.unwrap_or_default();
    let Admission {
        limits: lim,
        day,
        wait,
        gone,
        egress,
    } = Admission::take(rt, principal, false).await?;
    let spec = spec(name);
    // the audit row, the answer and the error of a call whose last commit was not confirmed: the database may have
    // carried it out
    let mut unheard: Option<(AuditRow, Sealed, Fail)> = None;
    let outcome: Result<Sealed, ToolError> = async {
        if gone {
            return Err(v2_contract::scope_missing());
        }
        if let Some(w) = wait {
            return Err(ToolError::fix(
                "rate_limited",
                "Too many calls for this token.",
                format!("Retry in {} s.", envelope::py_float(w)),
            )
            .with("retry_after_s", json!(w)));
        }
        let Some(spec) = spec else {
            return Err(ToolError::fix(
                "bad_input",
                format!("Unknown tool '{name}'."),
                "Call tools/list for the tools this token has.",
            ));
        };
        let work = Work {
            rt,
            svc,
            spec,
            args: &args,
            principal,
            meta,
            lim,
            day,
            before: &egress,
        };
        let ready = if spec.reads_one_state() {
            work.in_one_state().await
        } else if spec.name == imports::SUBMIT.name {
            async {
                validate_args(spec, &args)?;
                let mut tx = imports::begin_submit(&rt.pool, principal.token_id, &args).await?;
                let verification = imports::verify_submit(&mut tx, rt, principal, &args, lim, day).await?;
                work.in_one_transaction(tx, verification).await
            }
            .await
        } else {
            match rt.pool.begin().await {
                Ok(tx) => work.in_one_transaction(tx, Ok(None)).await,
                Err(e) => Err(e.into()),
            }
        };
        let (tx, v, row) = ready.map_err(|f| tool_error_of(f, name))?;
        match tx.commit().await {
            Ok(()) => Ok(v),
            Err(e) => {
                tracing::warn!(error = %e, "tool {name}: its last commit was not confirmed");
                unheard = Some((row, v, Fail::from(e)));
                // what the call failed with is told only once its row is known to be missing
                Err(internal())
            }
        }
    }
    .await;
    match outcome {
        Ok(v) => Ok(v),
        Err(mut err) => {
            let row = unheard.as_ref().map(|(row, ..)| *row);
            let (mut tx, counted, stored) = match count_or_find(rt, token_id, day, Some(name), row).await {
                Ok(found) => found,
                Err(e) if row.is_some() && spec.is_some_and(|s| !s.read_only) => {
                    tracing::error!(error = %e, "tool {name}: nothing tells whether its last commit is stored");
                    return Ok(egress.tool_error(&outcome_unknown(name, &args), v2_call(spec, &args)));
                }
                Err(e) => return Err(e),
            };
            match unheard {
                // the call is stored with its count and its audit row, and the second count goes with `tx`
                Some((_, answer, _)) if stored => return Ok(answer),
                Some((.., failed)) => err = tool_error_of(failed, name),
                None => {}
            }
            if !counted {
                // the token is gone, so the refusal no longer names what it reached
                err = v2_contract::scope_missing();
            }
            let mut e = tool_event(principal, if spec.is_some() { name } else { "unknown" }, meta);
            e.result_kind = Some(
                if DENIED_CODES.contains(&err.code.as_str()) {
                    "denied"
                } else {
                    "error"
                }
                .into(),
            );
            e.rows_out = Some(0);
            e.bytes_out = Some(0);
            if wait.is_none()
                && v2_call(spec, &args)
                && spec.is_some_and(|s| s.profile_bound)
                && let Some(profile) = args.get("profile").and_then(Value::as_str)
                && let Ok(perm) =
                    v2_contract::require_profile(&mut tx, principal, &rt.settings.secret_key, profile).await
            {
                e.profile_id = Some(perm.profile.id);
            }
            write_tool_audit(&mut tx, e, principal, spec, &args, 0).await?;
            tx.commit().await?;
            Ok(egress.tool_error(&err, v2_call(spec, &args)))
        }
    }
}

/// The rule a value broke, from the schema alone: its keyword and the schema's value for it, such as
/// `maximum 10` or `enum ["light", ...]`. Never the refused value.
fn schema_rule(schema: &Value, e: &jsonschema::ValidationError<'_>) -> String {
    let keyword = e.kind().keyword();
    match schema.pointer(e.schema_path().as_str()) {
        Some(rule) => format!("must satisfy {keyword} {rule}"),
        None => format!("must satisfy the schema's {keyword} rule"),
    }
}

/// `scope_missing` for a tool the token cannot use: what the tool needs, and what of it `held`
/// (the profile's scopes; None when no granted profile holds them) lacks.
fn spec_scope_missing(spec: &ToolSpec, held: Option<&Scopes>) -> ToolError {
    let lacks = |s: &str| held.is_none_or(|held| !held.contains(s));
    if spec.all_scopes.is_empty() {
        let missing: Vec<&str> = if spec.any_scope.iter().all(|s| lacks(s)) {
            spec.any_scope.to_vec()
        } else {
            Vec::new()
        };
        return v2_contract::scope_missing_for(spec.any_scope, &missing, true);
    }
    let mut missing: Vec<String> = spec
        .all_scopes
        .iter()
        .filter(|s| lacks(s))
        .map(|s| s.to_string())
        .collect();
    let mut needs: Vec<String> = spec.all_scopes.iter().map(|s| s.to_string()).collect();
    if !spec.any_scope.is_empty() && !spec.any_scope.iter().any(|s| spec.all_scopes.contains(s)) {
        let one_of = format!("one of {}", spec.any_scope.join(", "));
        if spec.any_scope.iter().all(|s| lacks(s)) {
            missing.push(one_of.clone());
        }
        needs.push(one_of);
    }
    let needs: Vec<&str> = needs.iter().map(String::as_str).collect();
    let missing: Vec<&str> = missing.iter().map(String::as_str).collect();
    v2_contract::scope_missing_for(&needs, &missing, false)
}

/// The schema error a v2 call reports: the deepest one, so an agent reads which field failed
/// (`fields.conditions.0.condition_kind`) and why, and the accepted values of a closed set.
/// The reason comes from the schema alone (`must satisfy maximum 10`), never from the refused
/// value: an agent-written string is never echoed back unwrapped.
fn v2_schema_error(spec: &ToolSpec, v: &jsonschema::Validator, instance: &Value) -> Option<ToolError> {
    let best = v
        .iter_errors(instance)
        .max_by_key(|e| e.instance_path().as_str().split('/').count())?;
    let mut path: Vec<String> = best
        .instance_path()
        .as_str()
        .split('/')
        .skip(1)
        .map(|s| s.replace("~1", "/").replace("~0", "~"))
        .collect();
    if let jsonschema::error::ValidationErrorKind::Required { property } = best.kind()
        && let Some(name) = property.as_str()
    {
        path.push(name.to_owned());
    }
    let allowed = match best.kind() {
        jsonschema::error::ValidationErrorKind::Enum { options } => options.as_array().cloned(),
        jsonschema::error::ValidationErrorKind::Constant { expected_value } => Some(vec![(**expected_value).clone()]),
        _ => None,
    };
    let reason = match (&allowed, best.kind()) {
        (Some(_), _) => "not an accepted value".to_string(),
        (None, jsonschema::error::ValidationErrorKind::Required { .. }) => "is required".to_string(),
        (None, _) => chars(&schema_rule(&(spec.input_schema)(), &best), 300),
    };
    Some(v2_contract::bad_input_at(&path.join("."), &reason, allowed.as_deref()))
}

fn validate_args(spec: &ToolSpec, args: &Map<String, Value>) -> ToolResult<()> {
    if spec.name == propose::SPEC.name {
        propose::check_limits(args)?;
    }
    let v2 = spec.is_v2();
    if let Some(v) = VALIDATORS.get(spec.name) {
        let instance = Value::Object(args.clone());
        if let Some(e) = v.iter_errors(&instance).next() {
            if v2 {
                if spec.name == change::SPEC.name
                    && let Some(detail) = health_log::schema_error(args, e.instance_path().as_str())
                {
                    return Err(detail.into());
                }
                return Err(v2_schema_error(spec, v, &instance)
                    .unwrap_or_else(v2_contract::bad_input)
                    .into());
            }
            let (place, message) = pyschema::python_error(args, &(spec.input_schema)()).unwrap_or_else(|| {
                let segs: Vec<String> = e
                    .instance_path()
                    .as_str()
                    .split('/')
                    .skip(1)
                    .map(|s| s.replace("~1", "/").replace("~0", "~"))
                    .collect();
                let place = if segs.is_empty() {
                    "arguments".to_string()
                } else {
                    segs.join(".")
                };
                (place, e.to_string())
            });
            return Err(ToolError::fix(
                "bad_input",
                format!("Invalid {place}: {}", chars(&message, 200)),
                "Check the tool's input schema.",
            )
            .into());
        }
    }
    Ok(())
}

/// One call's fixed parts.
#[derive(Clone, Copy)]
struct Work<'w> {
    rt: &'w Runtime,
    svc: &'w dyn Services,
    spec: &'static ToolSpec,
    args: &'w Map<String, Value>,
    principal: &'w Principal,
    meta: &'w Meta,
    lim: Limits,
    day: NaiveDate,
    /// The names and handles from before the call.
    before: &'w Egress,
}

/// The moment a call reads the store as of, decided once per call.
struct Pin {
    as_of: AsOf,
    family_history: Option<ownhealth_core::family::shared::History>,
}

/// What a call is allowed to read and from where.
struct Prepared {
    perm: Option<Permission>,
    pin: Pin,
    qhash: String,
    offset: usize,
    inner: Option<Value>,
}

/// An answer that is ready but not yet paid for: it goes out only after [`Work::settle`].
struct Answered {
    sealed: Sealed,
    body_text: String,
    extra_content: Vec<Value>,
    counters: Usage,
    profile_id: Option<Uuid>,
    audit_resources: Option<(&'static str, Vec<String>)>,
    audit_profile_handles: Vec<(String, Uuid)>,
    audit_record_handles: Vec<(String, Uuid)>,
    state: Option<DayState>,
}

type Tx = Transaction<'static, Postgres>;

/// The last transaction of a call, not yet committed, with the answer and its audit row.
type Settled = (Tx, Sealed, AuditRow);

/// A transaction in which every read sees one state of the store. It writes nothing and takes no row lock, so it
/// waits for another request only where that one has locked a whole table. The table lock must be the first statement,
/// and a plain `lock table`: any query, also a `select` that takes an advisory lock, fixes the snapshot. The
/// switch to partitions swaps the table while a call waits for this lock. A snapshot older than the switch
/// would find the new tables without the rows it moved, and a day that rests on a hidden import would look
/// like one without any.
pub(crate) async fn begin_snapshot(pool: &sqlx::PgPool) -> Result<Tx, Error> {
    let mut tx = pool
        .begin_with("begin isolation level repeatable read read only")
        .await?;
    sqlx::raw_sql("lock table only wearable_sample in access share mode")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

impl Work<'_> {
    /// The whole call in `tx`.
    async fn in_one_transaction(&self, mut tx: Tx, verification: imports::Verification) -> ToolResult<Settled> {
        let ready = self.prepare(&mut tx, None).await?;
        let answered = self.answer(&mut tx, ready, verification).await?;
        let (sealed, row) = self.settle(&mut tx, answered).await?;
        Ok((tx, sealed, row))
    }

    /// The call in three transactions, so that its data comes from one state of the store (issue 610). The audit
    /// chain takes no row from a snapshot, and a snapshot cannot check a budget another call is using up. So the
    /// first decides the moment of the read and waits for the writers it must see, the second reads, and the third
    /// stores the day's state, checks the budget, counts and writes the audit row. The data goes out only then.
    async fn in_one_state(&self) -> ToolResult<Settled> {
        let pool = &self.rt.pool;
        let pin = {
            let mut tx = pool.begin().await?;
            let ready = self.prepare(&mut tx, None).await?;
            if self.spec.name == wearables::SPEC.name
                && let Some(perm) = ready.perm.as_ref()
            {
                wearables::wait_for_writers(&mut tx, perm, self.args).await?;
            }
            tx.commit().await?;
            ready.pin
        };
        let answered = self.answer_in_snapshot(&pin).await?;
        let mut tx = pool.begin().await?;
        let (sealed, row) = self.settle(&mut tx, answered).await?;
        Ok((tx, sealed, row))
    }

    /// The access is read again here: a grant withdrawn or narrowed meanwhile counts for this answer.
    async fn answer_in_snapshot(&self, pin: &Pin) -> ToolResult<Answered> {
        let mut tx = begin_snapshot(&self.rt.pool).await?;
        let ready = self.prepare(&mut tx, Some(pin)).await?;
        let answered = self.answer(&mut tx, ready, Ok(None)).await?;
        tx.commit().await?;
        Ok(answered)
    }

    /// Check the arguments and the access, and decide the moment of the read unless `pin` holds it.
    async fn prepare(&self, conn: &mut PgConnection, pin: Option<&Pin>) -> ToolResult<Prepared> {
        let Work {
            rt,
            spec,
            args,
            principal,
            ..
        } = *self;
        let v2 = spec.is_v2();
        if !v2 || !spec.profile_bound {
            let profiles = access::accessible_profiles(&mut *conn, principal).await?;
            if !v2_contract::can_discover(spec, &profiles) {
                // Use the union only to explain missing scopes. Split grants still fail the
                // per-profile check above, even if the union would satisfy the tool.
                let held: Scopes = profiles.into_iter().flat_map(|p| p.scopes).collect();
                let partial = (!v2 && !spec.visible(&held)).then_some(&held);
                return Err(spec_scope_missing(spec, partial).into());
            }
        }
        validate_args(spec, args)?;

        let mut perm = None;
        if spec.profile_bound {
            let name = args.get("profile").and_then(Value::as_str);
            let opaque = name.is_some_and(v2_contract::is_profile_handle);
            let by_handle = v2_contract::by_handle_only(principal);
            let p = if v2 || opaque {
                let name = name
                    .filter(|name| !name.is_empty())
                    .ok_or_else(v2_contract::bad_input)?;
                v2_contract::require_profile(&mut *conn, principal, &rt.settings.secret_key, name).await?
            } else if by_handle {
                v1_profile_by_handle(&mut *conn, principal, &rt.settings.secret_key, name).await?
            } else {
                access::require(&mut *conn, principal, ProfileRef::from(name), None, None)
                    .await
                    .map_err(access_error)?
            };
            if !spec.visible(&p.scopes) {
                // minimal mode names no profile: the slug is a first name
                if v2 || opaque || by_handle {
                    return Err(spec_scope_missing(spec, Some(&p.scopes)).into());
                }
                let missing: Vec<&str> = spec
                    .all_scopes
                    .iter()
                    .chain(spec.any_scope)
                    .copied()
                    .filter(|s| !p.scopes.contains(*s))
                    .collect();
                let needs = if spec.all_scopes.is_empty() {
                    spec.any_scope.join(" or ")
                } else {
                    spec.all_scopes.join(" and ")
                };
                let mut refused = ToolError::fix(
                    "scope_missing",
                    format!("This token cannot use {} on profile '{}'.", spec.name, p.profile.slug),
                    format!("Needs {needs}; missing {}.", missing.join(", ")),
                );
                // the `needs` and `missing` lists every other scope_missing carries
                refused.extra = spec_scope_missing(spec, Some(&p.scopes)).extra;
                return Err(refused.into());
            }
            perm = Some(p);
        }

        let mut rest = Map::new();
        for (k, v) in args {
            if k != "cursor" {
                rest.insert(k.clone(), v.clone());
            }
        }
        let qhash = query_hash(&[
            json!(spec.name),
            json!(
                principal
                    .token_id
                    .map(|t| t.to_string())
                    .unwrap_or_else(|| "None".into())
            ),
            perm.as_ref()
                .map_or(Value::Null, |p: &Permission| json!(p.profile.id.to_string())),
            if v2 {
                v2_contract::filter_args(spec, args)
            } else {
                Value::Object(rest)
            },
        ]);
        let mut offset = 0usize;
        let mut inner = None;
        let requested_as_of = args.get("as_of").and_then(Value::as_str);
        let mut as_of = if v2 && let Some(value) = requested_as_of {
            let day = v2_contract::date(value).ok_or_else(v2_contract::bad_input)?;
            AsOf {
                day,
                at: Some(end_of_day(day)),
                label: day.to_string(),
            }
        } else {
            parse_as_of(requested_as_of)?
        };
        let mut family_history = None;
        // Every cursor is sealed: its sort key can hold a raw id or date that a pseudonymous or minimal
        // token must never read, so no tool hands out a cursor an agent can decode.
        if let Some(cursor) = args
            .get("cursor")
            .and_then(Value::as_str)
            .filter(|c| v2 || !c.is_empty())
        {
            let page = v2_contract::decode_page(&rt.settings.secret_key, &qhash, cursor)?;
            // A later page reads the store as of the first page's instant, so a finding withdrawn (or
            // restored) since then would still show (or stay hidden) on it: such a cursor is refused and
            // the agent starts over. A read with an explicit as_of answers for that instant and keeps paging.
            if requested_as_of.is_none()
                && let Some(p) = perm.as_ref()
                && ownhealth_genome::withdrawal::changed_since(
                    &mut *conn,
                    p.profile.id,
                    page.cutoff.with_timezone(&Utc),
                )
                .await?
            {
                return Err(ToolError::fix(
                    "bad_input",
                    "A genome finding was withdrawn or restored after the first page, so this cursor is out of date.",
                    "Repeat the call without cursor.",
                )
                .into());
            }
            as_of.at = Some(page.cutoff);
            as_of.day = page.cutoff.date_naive();
            as_of.label = as_of.day.to_string();
            // later pages read shared relatives at the history the first page captured
            family_history = page.family_history;
            if v2 {
                inner = Some(page.after);
            } else {
                offset = page.after.get("off").and_then(Value::as_u64).unwrap_or(0) as usize;
                inner = page.after.get("inner").cloned().filter(|v| !v.is_null());
            }
        }

        if let Some(pin) = pin {
            as_of = pin.as_of.clone();
            family_history = pin.family_history;
        }
        if as_of.at.is_none() {
            // Pin the cutoff and its day together, so every page of a paginated answer reports the
            // same store even when the floor is ahead of the current clock.
            let mut cutoff = current_cutoff(&mut *conn).await?;
            // Before any withdrawal or restore of a genome finding in flight on the profile: one that
            // commits after this page then stamps later than the cutoff, and its next page is refused.
            if let Some(p) = perm.as_ref() {
                cutoff = writers_cutoff(
                    &mut *conn,
                    ownhealth_genome::withdrawal::WRITE_LOCK_CLASSID,
                    p.profile.id,
                    cutoff,
                )
                .await?;
            }
            as_of.day = cutoff.date_naive();
            as_of.label = as_of.day.to_string();
            as_of.at = Some(cutoff);
        }

        if v2
            && requested_as_of.is_none()
            && args.get("cursor").is_none()
            && pin.is_none()
            && let Some(household) = principal.household_id
        {
            family_history = Some(ownhealth_core::family::shared::capture(&mut *conn, household).await?);
        }
        Ok(Prepared {
            perm,
            pin: Pin { as_of, family_history },
            qhash,
            offset,
            inner,
        })
    }

    /// Read and render the answer.
    async fn answer(
        &self,
        conn: &mut PgConnection,
        ready: Prepared,
        verification: imports::Verification,
    ) -> ToolResult<Answered> {
        let Work {
            rt,
            svc,
            spec,
            args,
            principal,
            lim,
            day,
            before,
            ..
        } = *self;
        let Prepared {
            perm,
            pin: Pin { as_of, family_history },
            qhash,
            offset,
            inner,
        } = ready;
        let transfer = imports::is_transfer(spec.name);
        let token_lock = if transfer || spec.name == propose::SPEC.name {
            // Transfer egress and proposal accounting share the same token lock as the receipts.
            match principal.token_id {
                Some(id) => Some(lock_token(&mut *conn, id).await?),
                None => None,
            }
        } else {
            None
        };
        let usage = limits::usage(&mut *conn, principal.token_id.unwrap_or_default(), day).await?;
        let mode = redact::stricter(&principal.identity_mode, None);
        let lang: String = ownhealth_core::langs::mcp_lang(&principal.lang).into();
        let majority = majority_of(&mut *conn, perm.as_ref()).await?;
        let mut call = Call {
            conn: &mut *conn,
            rt,
            svc,
            principal,
            perm,
            args: args.clone(),
            as_of,
            lang,
            units: principal.units.clone(),
            mode,
            offset,
            inner_cursor: inner,
            usage,
            limits: lim,
            tool: spec.name.to_string(),
            majority,
            family_history,
            state: None,
        };
        let answer = if transfer && !spec.read_only {
            let lock = token_lock.as_ref().ok_or_else(v2_contract::scope_missing)?;
            imports::write(&mut call, verification, lock, day).await?
        } else {
            run_tool(&mut call).await?
        };
        let secret = &rt.settings.secret_key;
        let egress = Egress::after(&mut *call.conn, secret, principal, before, call.perm.as_ref()).await?;
        let counters = answer.counters;
        let audit_profile = answer.audit_profile_id;
        let audit_resources = answer.audit_resources.clone();
        let audit_profile_handles = answer.audit_profile_handles.clone();
        let audit_record_handles = egress.shown_handles(
            answer.audit_record_handles.clone(),
            call.as_of.day,
            v2_call(Some(spec), args),
        );
        let extra_content = answer.extra_content.clone();
        let (sealed, body_text) = finish(&mut call, answer, &qhash, secret, &egress).await?;
        let profile_id = if spec.profile_bound {
            call.perm.as_ref().map(|p| p.profile.id)
        } else {
            audit_profile
        };
        let state = call.state.take();
        Ok(Answered {
            sealed,
            body_text,
            extra_content,
            counters,
            profile_id,
            audit_resources,
            audit_profile_handles,
            audit_record_handles,
            state,
        })
    }

    /// Check the day's budget, count the answer and write its audit row, or refuse it. The caller commits.
    async fn settle(&self, conn: &mut PgConnection, answered: Answered) -> ToolResult<(Sealed, AuditRow)> {
        let Work {
            svc,
            spec,
            args,
            principal,
            meta,
            lim,
            day,
            ..
        } = *self;
        let token_id = principal.token_id.unwrap_or_default();
        let Answered {
            sealed,
            body_text,
            extra_content,
            counters,
            profile_id,
            audit_resources,
            audit_profile_handles,
            audit_record_handles,
            state,
        } = answered;
        let env = sealed.value();
        // every other lock of this transaction comes before the usage row
        if let Some(state) = &state {
            state.store(&mut *conn, svc).await?;
        }
        session_report_enabled(&mut *conn, principal.household_id).await?;
        let usage = limits::lock_usage(&mut *conn, token_id, day).await?;
        let facts = count_facts(env.get("data").unwrap_or(&Value::Null)) as i64;
        let nbytes = (dumps(env).len() + body_text.len()) as i64;
        if usage.facts + facts > lim.egress_facts_per_day || usage.bytes + nbytes > lim.egress_bytes_per_day {
            return Err(ToolError::fix(
            "egress_budget_exhausted",
            "This token's daily budget is used up.",
            "It resets at 00:00 in the install's timezone, on resets_on. Until then ask for less: a lower limit or narrower filters.",
        )
        .with("resets_on", json!(day.succ_opt().unwrap_or(day).to_string()))
        .with("facts_today", json!(usage.facts))
        .with("bytes_today", json!(usage.bytes))
        .into());
        }
        let add = Usage {
            calls: 1,
            facts,
            bytes: nbytes,
            lookups: counters.lookups,
            proposals: counters.proposals,
        };
        limits::add_usage(&mut *conn, token_id, day, add).await?;
        let data = env.get("data").cloned().unwrap_or(Value::Null);
        let mut e = tool_event(principal, spec.name, meta);
        e.profile_id = profile_id;
        let truncated = env
            .pointer("/budget/truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        e.result_kind = Some(if truncated { "budget_cut" } else { "ok" }.into());
        e.rows_out = Some(i32::try_from(facts).unwrap_or(i32::MAX));
        e.bytes_out = Some(i32::try_from(nbytes).unwrap_or(i32::MAX));
        // a v2 answer cites sources in its evidence too
        let ids = collect_src_ids(if v2_call(Some(spec), args) { env } else { &data });
        let mut srcs: Vec<String> = ids.into_iter().take(500).collect();
        // the source a read opened is named by `src_id`, not by a `src` beside a fact (issue 553)
        if (v2_call(Some(spec), args) || spec.name == source::SPEC.name)
            && let Some(id) = data.get("src_id").and_then(Value::as_str)
            && !srcs.iter().any(|src| src == id)
        {
            srcs.push(id.into());
        }
        e.src_ids = (spec.name != profiles::SPEC.name && !srcs.is_empty()).then_some(srcs);
        e.withheld = env.get("withheld").cloned();
        if spec.name == profiles::SPEC.name {
            e.resource_type = Some("profile".into());
            e.resource_ids = Some(v2_contract::returned_ids(
                &data,
                "profiles",
                "profile",
                &audit_profile_handles,
            ));
        } else if spec.name == records::SPEC.name {
            e.resource_type = Some(data.get("kind").and_then(Value::as_str).unwrap_or("record").into());
            e.resource_ids = Some(v2_contract::returned_ids(&data, "records", "id", &audit_record_handles));
            if e.resource_type.as_deref() == Some("observation") {
                let categories: BTreeSet<_> = data["records"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|row| row["fields"]["category"].as_str())
                    .filter(|category| matches!(*category, "lab" | "vital" | "wearable"))
                    .collect();
                if !categories.is_empty() {
                    e.args_summary = Some(format!(
                        "categories={}",
                        categories.into_iter().collect::<Vec<_>>().join(",")
                    ));
                }
            }
        } else if spec.name == activity::SPEC.name {
            e.resource_type = Some("timeline".into());
            e.resource_ids = Some(v2_contract::returned_ids(
                &data,
                "events",
                "record_id",
                &audit_record_handles,
            ));
        } else if spec.name == genome_comparisons::SPEC.name {
            let kind = if data.get("view").and_then(Value::as_str) == Some("events") {
                "genome_event"
            } else {
                "genome_dataset"
            };
            e.resource_type = Some(kind.into());
            e.resource_ids = Some(v2_contract::returned_ids(&data, "items", "id", &audit_record_handles));
        } else if spec.name == family_records::SPEC.name {
            let view = data.get("view").and_then(Value::as_str).unwrap_or("members");
            if view == "patterns" {
                e.resource_type = Some("family_pattern".into());
                e.resource_ids = Some(
                    data["items"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|row| row["code"].as_str().map(str::to_owned))
                        .collect(),
                );
            } else {
                let kind = match view {
                    "pedigree" => "family_edge",
                    "staged_evidence" => "family_ancestor_document",
                    _ => "family_member",
                };
                e.resource_type = Some(kind.into());
                e.resource_ids = Some(v2_contract::returned_ids(&data, "items", "id", &audit_record_handles));
            }
        } else if spec.name == documents::SPEC.name {
            e.resource_type = Some("document".into());
            e.resource_ids = Some(v2_contract::returned_ids(
                &data,
                "documents",
                "doc_id",
                &audit_record_handles,
            ));
        } else if spec.name == cycle::LIST_SPEC.name {
            e.resource_type = Some("cycle_entry".into());
            e.resource_ids = Some(v2_contract::returned_ids(&data, "records", "id", &audit_record_handles));
        } else if spec.name == cycle::HISTORY_SPEC.name {
            // the periods and every day or period a derived cycle cites, as the REST history names them
            e.resource_type = Some("cycle_history".into());
            e.resource_ids = Some(cycle::history_returned_ids(&data, &audit_record_handles));
        } else if spec.name == notes::LIST_SPEC.name {
            e.resource_type = Some("note".into());
            e.resource_ids = Some(v2_contract::returned_ids(&data, "notes", "id", &audit_record_handles));
        } else if spec.name == notes::GET_SPEC.name {
            // One note, and only when the answer still carries it.
            e.resource_type = Some("note".into());
            let shown = json!({"notes": data.get("note").into_iter().cloned().collect::<Vec<_>>()});
            e.resource_ids = Some(v2_contract::returned_ids(&shown, "notes", "id", &audit_record_handles));
        } else if spec.name == notes::DIRECTIVES_SPEC.name {
            e.resource_type = Some("care_directive".into());
            e.resource_ids = Some(v2_contract::returned_ids(
                &data,
                "directives",
                "id",
                &audit_record_handles,
            ));
        } else if let Some((kind, ids)) = audit_resources {
            e.resource_type = Some(kind.into());
            e.resource_ids = Some(ids);
        }
        let not_assessed = env.get("not_assessed").and_then(Value::as_array).map_or(0, Vec::len);
        let row = write_tool_audit(conn, e, principal, Some(spec), args, not_assessed).await?;
        let mut content = vec![json!({"type": "text", "text": body_text})];
        content.extend(extra_content);
        let answer = sealed.frame(|env| {
            json!({
                "content": content,
                "structuredContent": env,
                "isError": false,
            })
        });
        Ok((answer, row))
    }
}

/// Call before filtering, counting, sorting or limiting a domain collection.
pub async fn visible_v2_rows(call: &mut Call<'_>, rows: Vec<Value>) -> ToolResult<(Vec<Value>, Withheld)> {
    let mut withheld = Withheld::default();
    let data = prune_v2(call, Value::Array(rows), &mut withheld).await?;
    let rows = match data {
        Value::Array(rows) => rows,
        _ => Vec::new(),
    };
    Ok((rows, withheld))
}

/// Apply the record gate before using any rows or their linked identifiers.
pub(super) async fn visible_record_rows(call: &mut Call<'_>, rows: Vec<Value>) -> ToolResult<(Vec<Value>, Withheld)> {
    let perm = call.perm()?.clone();
    let policy = call.gate()?;
    let mut withheld = Withheld::default();
    let data = Value::Array(rows);
    let ids = collect_src_ids(&data);
    let hidden = gate::hidden_v2_record_sources(&mut *call.conn, &perm, policy, &ids).await?;
    let Value::Array(rows) = gate::prune(data, &hidden, &mut withheld) else {
        unreachable!("pruning an array returns an array");
    };
    Ok((rows, withheld))
}

async fn prune_v2(call: &mut Call<'_>, data: Value, withheld: &mut Withheld) -> ToolResult<Value> {
    let perm = call.perm()?.clone();
    let policy = call.gate()?;
    let profile_source = perm
        .has("read:summary")
        .then(|| v2_contract::profile_source(&call.rt.settings.secret_key, call.principal, perm.profile.id));
    let ids = collect_src_ids(&data);
    let at = call.withdrawn_at();
    let hidden = gate::hidden_v2_reasons(&mut *call.conn, &perm, policy, &ids, profile_source.as_deref(), at).await?;
    Ok(gate::prune(data, &hidden, withheld))
}

/// Prune, redact, cut to the budget, seal the cursor, render the text block.
async fn finish_envelope(
    call: &mut Call<'_>,
    mut answer: Answer,
    qhash: &str,
    secret: &str,
    egress: &Egress,
) -> ToolResult<(Sealed, String)> {
    let mut data = Value::Object(std::mem::take(&mut answer.data));
    let v2 = v2_call(spec(&call.tool), &call.args);
    let mut evidence = Value::Array(std::mem::take(&mut answer.evidence));
    let mut withheld = Withheld::default();
    withheld.merge(answer.withheld.as_ref());
    if v2 && call.perm.is_some() && answer.prune {
        let mut gated = prune_v2(call, json!({"data": data, "evidence": evidence}), &mut withheld).await?;
        data = gated["data"].take();
        evidence = gated["evidence"].take();
    } else if let Some(perm) = call.perm.as_ref()
        && answer.prune
    {
        let g = gate::genome_gate(perm, access::today(), call.majority);
        let ids = collect_src_ids(&data);
        // withdrawn as of the instant the answer reads the store, as its rows were read
        let at = call.withdrawn_at();
        let hidden = gate::hidden_reasons_for(&mut *call.conn, perm, g, &ids, false, at).await?;
        data = gate::prune(data, &hidden, &mut withheld);
    }
    // whether the minor rule applies to this person, never how much it hides: with a hidden result and without
    // one the answer is the same
    if let Some(perm) = call.perm.as_ref() {
        let minor = gate::genome_gate(perm, access::today(), call.majority).minor;
        withheld.minor_rule = i64::from(minor && perm.has("read:genome"));
    }
    let page_keys: Option<Vec<_>> = answer.keyset.as_ref().map(|page| {
        answer
            .pageable
            .and_then(|key| data.get(key))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .skip(call.offset)
            .map(page.key)
            .collect()
    });
    let evidence = match evidence {
        Value::Array(a) => a,
        _ => Vec::new(),
    };
    let data = match data {
        Value::Object(m) => m,
        _ => Map::new(),
    };

    let budget = answer.budget.min(MAX_BUDGET);
    let key = answer.pageable;
    let items: Vec<Value> = match key.and_then(|k| data.get(k)) {
        Some(Value::Array(a)) => a.iter().skip(call.offset).cloned().collect(),
        _ => Vec::new(),
    };
    let pin = match call.as_of.at {
        Some(a) => a,
        None => current_cutoff(&mut *call.conn).await?,
    };
    // every page carries the family history the first page captured (section 5.3)
    let seal = |after: Value| {
        v2_contract::encode_page(
            secret,
            qhash,
            &v2_contract::Cursor {
                cutoff: pin,
                after,
                family_history: call.family_history,
            },
        )
    };
    let profile = match call.perm.as_ref() {
        // a slug is a first name: minimal mode names the profile by its opaque handle on every tool;
        // a legacy tool with a keyset (list_pending_documents) otherwise keeps naming it by slug
        Some(p)
            if v2
                || call.mode == "minimal"
                || (answer.keyset.is_some() && spec(&call.tool).is_some_and(ToolSpec::is_v2)) =>
        {
            if call.mode == "minimal" {
                json!(v2_contract::minimal_profile_handle(secret, call.principal, p))
            } else {
                json!(v2_contract::profile_handle(secret, call.principal, p))
            }
        }
        Some(p) => json!(p.profile.slug),
        None => json!(answer.profile_slug),
    };

    // the cursor format the call's decoder reads (`spec.is_v2()`, as `call_tool` decodes it)
    let v2_cursor = spec(&call.tool).is_some_and(ToolSpec::is_v2);
    let build = |n: usize| -> ToolResult<(Sealed, String, bool)> {
        let mut d = data.clone();
        let mut more = false;
        let mut cursor_key = None;
        if let Some(k) = key {
            d.insert(k.to_string(), Value::Array(items[..n.min(items.len())].to_vec()));
            more = n < items.len();
            if answer.keyset.is_none() && more {
                let mut cursor = json!({"off": call.offset + n});
                if call.tool == propose::SPEC.name {
                    cursor["inner"] = json!(propose::page_seal(
                        d["proposal_id"].as_str().unwrap_or_default(),
                        data.get(k)
                    ));
                }
                cursor_key = Some(cursor);
            }
        }
        if let Some(inner) = &answer.inner_next_cursor
            && !more
        {
            cursor_key = Some(json!({"inner": inner}));
        }
        let next_cursor = if let Some(page) = &answer.keyset {
            if (page.more || more)
                && let Some(last) = page_keys
                    .as_ref()
                    .and_then(|keys| n.checked_sub(1).and_then(|i| keys.get(i)))
            {
                // a legacy tool reads its key back as the inner cursor
                Some(seal(if v2_cursor {
                    last.clone()
                } else {
                    json!({"inner": last})
                })?)
            } else {
                None
            }
        } else {
            cursor_key.map(seal).transpose()?
        };
        if let Some(f) = answer.finalize {
            d = f(d);
        }
        let env = envelope::envelope(
            profile.clone(),
            &call.as_of.label,
            &call.lang,
            &call.mode,
            Value::Object(d),
            Fields {
                evidence: evidence.clone(),
                limitations: answer.limitations.clone(),
                not_assessed: answer.not_assessed.clone(),
                withheld: Some(withheld.as_map()),
                db_versions: answer.db_versions.clone(),
                next_cursor,
                budget: Some(json!({"tokens_est": 0, "truncated": key.is_some() && n < items.len()})),
                notice: answer.notice.clone(),
                ..Fields::default()
            },
        );
        let sealed = egress.envelope(env, call.as_of.day, v2);
        let body_text = crate::text::render(sealed.value(), &call.tool);
        let tokens = estimate_tokens(sealed.value()) + tokens_of(&body_text);
        let sealed = sealed.frame(|mut env| {
            if let Some(b) = env.get_mut("budget").and_then(Value::as_object_mut) {
                b.insert("tokens_est".into(), json!(tokens));
            }
            env
        });
        let fits = tokens <= budget && answer.max_bytes.is_none_or(|m| dumps(sealed.value()).len() < m);
        Ok((sealed, body_text, fits))
    };

    // An answer that cannot fit even with one item says so: an agent must not read an overrun
    // as a whole answer that happened to be long.
    let over = |(sealed, body_text, fits): (Sealed, String, bool)| {
        let sealed = if fits {
            sealed
        } else {
            sealed.frame(|mut env| {
                if let Some(b) = env.get_mut("budget").and_then(Value::as_object_mut) {
                    b.insert("over_budget".into(), Value::Bool(true));
                }
                env
            })
        };
        (sealed, body_text)
    };
    let first = build(items.len())?;
    if first.2 || items.is_empty() {
        return Ok(over(first));
    }
    // always return at least one item, so paging moves forward
    let (mut lo, mut hi) = (1usize, items.len() - 1);
    let mut best = build(1)?;
    while lo <= hi {
        let mid = (lo + hi) / 2;
        let attempt = build(mid)?;
        if attempt.2 {
            best = attempt;
            lo = mid + 1;
        } else {
            if mid == 0 {
                break;
            }
            hi = mid - 1;
        }
    }
    Ok(over(best))
}

/// Finish the envelope and record any document content before the read can commit.
pub async fn finish(
    call: &mut Call<'_>,
    answer: Answer,
    qhash: &str,
    secret: &str,
    egress: &Egress,
) -> ToolResult<(Sealed, String)> {
    let document_text = answer.document_text;
    let has_image = answer.extra_content.iter().any(|block| block["type"] == "image");
    let (env, body_text) = finish_envelope(call, answer, qhash, secret, egress).await?;
    let data = &env.value()["data"];
    let has_document_text = match call.tool.as_str() {
        "get_document_page" => envelope::is_untrusted(&data["words"]),
        "get_source" => envelope::is_untrusted(&data["text"]),
        _ => document_text.is_some_and(|has_text| has_text(data)),
    };
    if (has_document_text || has_image)
        && let Some(token_id) = call.principal.token_id
    {
        let lock = lock_token(&mut *call.conn, token_id).await?;
        lock.mark_document_read(&mut *call.conn).await?;
    }
    Ok((env, body_text))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ownhealth_core::pyjson::py_isoformat;

    /// Issue 530: the agent learns that nothing was saved and that a retry does not help.
    #[test]
    fn a_write_refused_on_a_newer_schema_says_why() {
        let refused = tool_error_of(Fail::Core(Error::SchemaNewer(vec![9999])), "synthetic");
        assert_eq!(refused.code, "schema_newer");
        assert!(refused.message.contains("saved nothing"), "{refused:?}");
        let fix = refused.fix.unwrap_or_default();
        assert!(fix.starts_with("Do not try again"), "{fix}");
        // control: any other fault keeps the general answer
        let other = tool_error_of(Fail::Core(Error::NotImplemented("synthetic")), "synthetic");
        assert_eq!(other.code, "internal_error");
    }

    #[tokio::test]
    async fn submit_proposal_cap_uses_the_day_charged_by_the_pipeline() -> anyhow::Result<()> {
        use ownhealth_auth::tokens::{TokenIn, create_token};
        use ownhealth_core::documents::import_transfer::{BeginImport, DocumentFormat, ImportKind, TransferAccess};
        use ownhealth_core::testing::TestDb;

        let db = TestDb::new().await?;
        let dir = tempfile::tempdir()?;
        let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
        let mut tx = rt.pool.begin().await?;
        let family = ownhealth_core::demo::create_rivera_family(&mut tx, "Synthetic quota household").await?;
        let profile = family.profiles["alex"];
        let token = create_token(
            &mut tx,
            &TokenIn {
                user_id: family.users["alex"],
                label: "Synthetic quota token",
                profile_ids: vec![profile],
                scopes: vec!["read:records".into(), "write:propose".into()],
                default_profile: None,
                days: 1,
                identity_mode: "full",
                lang: "en",
                units: "si",
            },
        )
        .await?;
        let principal = access::live_mcp_principal(&mut tx, token.id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("live test token"))?;
        let access = TransferAccess::for_mcp_token(&mut tx, token.id, profile).await?;
        let staging = ownhealth_core::documents::import_transfer::begin_document(
            &mut tx,
            &rt.blobs,
            &access,
            BeginImport {
                kind: ImportKind::Document,
                filename: "synthetic.pdf",
                bytes: 1,
                sha256: &"0".repeat(64),
                timezone: None,
            },
            DocumentFormat::Pdf,
        )
        .await?;
        let today = limits::today(&mut tx).await?;
        let charged_day = today.pred_opt().unwrap();
        limits::add_usage(
            &mut tx,
            token.id,
            charged_day,
            Usage {
                proposals: 1,
                ..Usage::default()
            },
        )
        .await?;
        let args = json!({"profile": "alex", "transfer_id": staging.upload_id, "request_id": Uuid::new_v4()});
        let args = args.as_object().unwrap();
        let limits = Limits {
            proposals_per_day: 1,
            ..Limits::default()
        };
        let preflight = imports::verify_submit(&mut tx, &rt, &principal, args, limits, charged_day).await;
        assert!(matches!(preflight, Err(Fail::Tool(error)) if error.code == "propose_cap"));
        let work = Work {
            rt: &rt,
            svc: &crate::services::Lanes,
            spec: &imports::SUBMIT,
            args,
            principal: &principal,
            meta: &Meta::default(),
            lim: limits,
            day: charged_day,
            before: &Egress::reference_only(&principal),
        };
        let result = work.in_one_transaction(tx, Ok(None)).await;
        assert!(matches!(result, Err(Fail::Tool(error)) if error.code == "propose_cap"));
        Ok(())
    }

    #[test]
    fn every_input_schema_compiles_and_the_list_is_sorted() {
        let names: Vec<&str> = REGISTRY.iter().map(|s| s.name).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
        assert_eq!(VALIDATORS.len(), REGISTRY.len());
    }

    /// Issue 640: only a call that means the same person again, or a second cancellation, is safe to send again.
    #[test]
    fn a_lost_call_is_safe_to_repeat_only_when_it_names_its_profile() {
        let id = "3f2c9a4e-8b1d-4c7a-9e2f-5a6b7c8d9e0f";
        let cases = [
            ("propose", json!({"profile": "alex", "request_id": id}), true),
            ("propose", json!({"profile": id, "request_id": id}), true),
            ("propose", json!({"request_id": id}), false),
            ("propose", json!({"profile": null, "request_id": id}), false),
            ("propose", json!({"profile": "", "request_id": id}), false),
            ("propose", json!({"profile": "me", "request_id": id}), false),
            ("propose_change", json!({"profile": "me", "request_id": id}), false),
            ("propose", json!({"profile": "alex"}), false),
            ("propose", json!({"profile": "alex", "request_id": null}), false),
            ("cancel_import", json!({"profile": "me"}), true),
        ];
        for (tool, args, safe) in cases {
            let told = outcome_unknown(tool, args.as_object().expect("an object"))
                .fix
                .unwrap_or_default();
            assert_eq!(
                told.starts_with("Send the same call again"),
                safe,
                "{tool} {args}: {told}"
            );
            assert_eq!(told.starts_with("Ask the person"), !safe, "{tool} {args}: {told}");
        }
    }

    #[test]
    fn args_summary_hashes_free_text() {
        let args = json!({"query": "colesterol de mi padre", "profile": "alex", "detail": "full",
                          "flagged_only": true, "cursor": "x", "based_on": ["src_a", "doc_1"], "n": 2.5});
        let s = args_summary(args.as_object().unwrap());
        assert_eq!(
            s,
            format!(
                "based_on=src_a,doc_1 detail=full flagged_only=True n=2.5 profile=alex query={}",
                hash_arg("colesterol de mi padre")
            )
        );
    }

    #[test]
    fn iso_datetimes() {
        let dt = parse_iso_datetime("2026-11-07T23:30:00-05:00").unwrap();
        assert_eq!(dt.date_naive(), NaiveDate::from_ymd_opt(2026, 11, 7).unwrap());
        assert_eq!(py_isoformat(&dt), "2026-11-07T23:30:00-05:00");
        assert_eq!(
            py_isoformat(&parse_iso_datetime("2026-11-07 10:00").unwrap()),
            "2026-11-07T10:00:00+00:00"
        );
        assert_eq!(
            py_isoformat(&parse_iso_datetime("2026-11-07T10:00:00.123456Z").unwrap()),
            "2026-11-07T10:00:00.123456+00:00"
        );
        assert!(parse_iso_datetime("2026-13-07T10:00").is_none());
        assert_eq!(
            py_isoformat(&end_of_day(NaiveDate::from_ymd_opt(2024, 1, 1).unwrap())),
            "2024-01-01T23:59:59.999999+00:00"
        );
    }
}
