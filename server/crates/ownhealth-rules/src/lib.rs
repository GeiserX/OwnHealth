//! Lane E: rules and state (`state/`, `rules/`; architecture.md 11, mcp.md 4, 5.6). The rule pack
//! (`data/rules/pack/*.yaml`) and the CPIC snapshot are read unchanged. Canonical
//! JSON and `state_hash` are in `ownhealth_core::canonical` (byte-identical to Python).
//!
//! ```text
//! body     = build_state(conn, profile, as_of, None)   // language-neutral, includes state_hash
//! response = render(&body, lang, units, identity_mode, scopes)
//! ```
//!
//! `status_word` is the single place that maps a value to ok / watch / out / stale / nodata; the UI
//! and MCP never compute it themselves. The body holds codes, parameters and printed values only:
//! language, unit preference, identity mode and the caller are not inputs, so every token sees the
//! same `state_hash` for the same data.

pub mod calc;
pub mod cited;
pub mod claims;
pub mod drugs;
pub mod engine;
pub mod family;
pub mod gaps;
pub mod genome;
pub mod glance;
pub mod next_draw;
pub mod num;
pub mod pack;
pub mod phenotype;
pub mod prevention;
pub mod rendering;
pub mod summary;
pub mod wording;

use chrono::{DateTime, NaiveDate, Utc};
use futures::future::BoxFuture;
use ownhealth_core::access::{Scopes, today_utc};
use ownhealth_core::jobs::{self, Job, JobContext, JobError};
use ownhealth_core::{Error, Result};
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

pub use drugs::DrugDay;
pub use engine::{
    DaysLeftOut, comparable_unit, effective_group, has_prior_comparable_exact, is_point_unassessed, normalized_flag,
};
pub use ownhealth_core::canonical::{canonical_json, state_hash};
pub use pack::{Pack, PackError, cpic_snapshot, cpic_snapshot_sha256, load_pack};
pub use rendering::{groups_of, named_groups};

pub const STATUS_WORDS: [&str; 5] = ["ok", "watch", "out", "stale", "nodata"];
pub const STATE_SCHEMA: &str = "ownhealth.state/v1";
pub const MAX_STATE_BYTES: usize = 2048;

/// `ownhealth-rules 0.1.0`, or `ownhealth-rules 0.1.0+local.<sha8>` with overrides.
pub fn rules_version() -> Result<String> {
    Ok(load_pack()?.version.clone())
}

/// Drop None values from objects: the body is a byte budget (2 KB).
fn compact(v: Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k, compact(v)))
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.into_iter().map(compact).collect()),
        other => other,
    }
}

fn med(m: &Map<String, Value>) -> Value {
    json!({
        "name": m.get("name"),
        "strength": m.get("strength"),
        "since": m.get("started"),
        "src": m.get("src_id"),
    })
}

/// Project an evaluation to the language-neutral body (no hash). The body repeats nothing the pack
/// already fixes: the kind follows from the reason; severity, the RCV, the trend length and a stale
/// window from the rule; the LOINC code from the group unless the value carried another one.
pub fn body_from(ev: &engine::Evaluation, pack: &Pack) -> Value {
    const DROP: [&str; 5] = ["kind", "severity", "rcv_pct", "n", "window_days"];
    let flags: Vec<Value> = ev
        .flags
        .iter()
        .map(|f| {
            let mut out: Map<String, Value> = f
                .iter()
                .filter(|(k, _)| !DROP.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if f.get("kind").and_then(Value::as_str) == Some("gene_drug") {
                out.shift_remove("date");
            }
            let group = f.get("group").and_then(Value::as_str).unwrap_or_default();
            let loinc = out
                .get("loinc")
                .and_then(Value::as_str)
                .filter(|l| !l.is_empty())
                .map(str::to_string);
            if loinc.is_some() && loinc == pack.default_loinc(group) {
                out.shift_remove("loinc");
            }
            Value::Object(out)
        })
        .collect();
    let stale: Vec<Value> = ev
        .stale
        .iter()
        .map(|s| {
            Value::Object(
                s.iter()
                    .filter(|(k, _)| !DROP.contains(&k.as_str()))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            )
        })
        .collect();
    let sensitive = ev.withheld_sensitive + ev.genome_withheld_sensitive;
    let minor = ev.genome_withheld_minor;
    let withheld = if sensitive != 0 || minor != 0 {
        json!({"sensitive": sensitive, "minor_rule": minor})
    } else {
        Value::Null
    };
    let systems: Map<String, Value> = ev.systems.iter().map(|s| (s.key.clone(), json!(s.status))).collect();
    let body = json!({
        "schema": STATE_SCHEMA,
        "profile": ev.slug,
        "as_of": engine::iso(ev.as_of),
        "rules": pack.version,
        "derivation": if ev.derivation.is_empty() { Value::Null } else { json!(ev.derivation) },
        "flags": flags,
        "stale": stale,
        "never_measured": ev.never_measured,
        "systems": systems,
        "medications": ev.medications.iter().map(med).collect::<Vec<_>>(),
        "supplements": ev.supplements.iter().map(med).collect::<Vec<_>>(),
        "conditions": ev.conditions.iter().map(|c| json!({
            "name": c.get("text"),
            "verification": c.get("verification_status"),
            "since": c.get("onset"),
            "src": c.get("src_id"),
        })).collect::<Vec<_>>(),
        "notes": ev.notes,
        "pending": ev.pending,
        "corrections": ev.corrections,
        "freshness": ev.freshness,
        "withheld": withheld,
    });
    compact(body)
}

/// Upsert the snapshot for (profile, as_of, pack). Writes nothing when the hash is unchanged.
pub async fn store_snapshot(conn: &mut PgConnection, profile_id: Uuid, body: &Value, pack: &Pack) -> Result<bool> {
    upsert_snapshot(conn, profile_id, body, pack, Replace::Any).await
}

/// Which stored state a new one may replace.
enum Replace {
    Any,
    /// Only the one stored at this time, and none when there was none.
    StoredAt(Option<DateTime<Utc>>),
}

/// The key of a body's snapshot beside its profile: the day and the pack.
fn snapshot_key(body: &Value, pack: &Pack) -> Result<(DateTime<Utc>, Vec<u8>)> {
    let as_of = body
        .get("as_of")
        .and_then(Value::as_str)
        .and_then(engine::parse_date)
        .ok_or_else(|| Error::Invalid("state body without as_of".into()))?;
    let rules_sha = hex::decode(&pack.sha256).map_err(|e| Error::Invalid(e.to_string()))?;
    Ok((engine::day_end(as_of) - chrono::Duration::days(1), rules_sha))
}

async fn upsert_snapshot(
    conn: &mut PgConnection,
    profile_id: Uuid,
    body: &Value,
    pack: &Pack,
    replace: Replace,
) -> Result<bool> {
    let (as_of, rules_sha) = snapshot_key(body, pack)?;
    let hash = body.get("state_hash").and_then(Value::as_str).unwrap_or_default();
    let hash = hex::decode(hash.split_once(':').map_or(hash, |(_, h)| h)).map_err(|e| Error::Invalid(e.to_string()))?;
    let (any, stored_at) = match replace {
        Replace::Any => (true, None),
        Replace::StoredAt(at) => (false, at),
    };
    let row: Option<i32> = sqlx::query_scalar(
        "insert into state_snapshot (profile_id, as_of, rules_version, rules_sha256, derivation_version, \
         state_hash, body) values ($1, $2, $3, $4, $5, $6, $7) \
         on conflict (profile_id, as_of, rules_sha256) do update set state_hash = excluded.state_hash, \
         body = excluded.body, derivation_version = excluded.derivation_version, created_at = now() \
         where state_snapshot.state_hash <> excluded.state_hash \
         and ($8 or state_snapshot.created_at = $9) returning 1",
    )
    .bind(profile_id)
    .bind(as_of)
    .bind(&pack.version)
    .bind(rules_sha)
    .bind(body.get("derivation").and_then(Value::as_str).unwrap_or_default())
    .bind(hash)
    .bind(sqlx::types::Json(body))
    .bind(any)
    .bind(stored_at)
    .fetch_optional(conn)
    .await?;
    Ok(row.is_some())
}

/// Store the state a REPEATABLE READ transaction read, then end that transaction. If another
/// transaction stored the day's row after this one's snapshot began, Postgres refuses the upsert
/// with 40001. The write is then dropped: the caller already holds all it read, so the
/// transaction rolls back and the request goes on. The stored row is the other transaction's,
/// which is usually but not always newer than the one read (an older print can store first); the
/// snapshot keeps one row per profile, day and pack, and nothing reads it by hash yet. Any other
/// error is returned.
pub async fn commit_read(mut tx: Transaction<'_, Postgres>, profile_id: Uuid, body: &Value) -> Result<()> {
    match store_snapshot(&mut tx, profile_id, body, &*load_pack()?).await {
        Ok(_) => tx.commit().await?,
        Err(Error::Db(e)) if serialization_failure(&e) => {
            tx.rollback().await?;
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

/// The body and the evaluation behind it: the dashboard renders from the same evaluation the hash
/// covers. Stores the snapshot for the current view (`known_at` None).
pub async fn build_with_evaluation(
    conn: &mut PgConnection,
    profile_id: Uuid,
    as_of: NaiveDate,
    known_at: Option<DateTime<Utc>>,
) -> Result<(Value, engine::Evaluation)> {
    let (body, ev) = evaluate_state(&mut *conn, profile_id, as_of, known_at).await?;
    if known_at.is_none() {
        store_snapshot(&mut *conn, profile_id, &body, &*load_pack()?).await?;
    }
    Ok((body, ev))
}

/// `build_with_evaluation` without its write: the caller reads the whole sheet first, then stores
/// the body and ends the transaction with `commit_read`.
pub async fn evaluate_state(
    conn: &mut PgConnection,
    profile_id: Uuid,
    as_of: NaiveDate,
    known_at: Option<DateTime<Utc>>,
) -> Result<(Value, engine::Evaluation)> {
    let pack = load_pack()?;
    let ev = engine::evaluate(&mut *conn, profile_id, as_of, &pack, known_at, None).await?;
    Ok((hashed_body(&ev, &pack)?, ev))
}

fn hashed_body(ev: &engine::Evaluation, pack: &Pack) -> Result<Value> {
    let mut body = body_from(ev, pack);
    let hash = state_hash(&body)?;
    if let Some(m) = body.as_object_mut() {
        m.insert("state_hash".into(), json!(hash));
    }
    Ok(body)
}

/// The language-neutral body with `state_hash`, stored in state_snapshot when the hash is new.
/// `known_at` evaluates what the store knew at that moment (rows recorded and not yet corrected
/// then); it selects rows only and is not part of the hash.
pub async fn build_state(
    conn: &mut PgConnection,
    profile_id: Uuid,
    as_of: NaiveDate,
    known_at: Option<DateTime<Utc>>,
) -> Result<Value> {
    Ok(build_with_evaluation(conn, profile_id, as_of, known_at).await?.0)
}

/// The current state for a reader who may not see the wearable days in `left_out`: the body and the hash of a
/// profile that never had them. It writes nothing. Only the state with nothing left out may be stored
/// ([`store_state`]), because the snapshot keeps the whole state.
pub async fn state_without(
    conn: &mut PgConnection,
    profile_id: Uuid,
    as_of: NaiveDate,
    left_out: &DaysLeftOut,
) -> Result<Value> {
    if left_out.is_empty() {
        return Ok(evaluate_state(conn, profile_id, as_of, None).await?.0);
    }
    let pack = load_pack()?;
    let ev = engine::evaluate_without(conn, profile_id, as_of, &pack, left_out).await?;
    hashed_body(&ev, &pack)
}

/// When the state that is stored for the profile, day and pack of `body` was stored. Read it in the snapshot
/// that built `body`, for [`store_state`].
pub async fn stored_at(conn: &mut PgConnection, profile_id: Uuid, body: &Value) -> Result<Option<DateTime<Utc>>> {
    let (as_of, rules_sha) = snapshot_key(body, &*load_pack()?)?;
    Ok(sqlx::query_scalar(
        "select created_at from state_snapshot where profile_id = $1 and as_of = $2 and rules_sha256 = $3",
    )
    .bind(profile_id)
    .bind(as_of)
    .bind(rules_sha)
    .fetch_optional(conn)
    .await?)
}

/// Store a state [`state_without`] built with nothing left out in an earlier snapshot, which had `stored_at`.
/// A state another transaction stored since then stays: it can be newer than this one.
pub async fn store_state(
    conn: &mut PgConnection,
    profile_id: Uuid,
    body: &Value,
    stored_at: Option<DateTime<Utc>>,
) -> Result<()> {
    upsert_snapshot(conn, profile_id, body, &*load_pack()?, Replace::StoredAt(stored_at)).await?;
    Ok(())
}

/// The wearable metrics the rules and the calculators read for `as_of`, and the days they read them from.
pub fn wearable_reads(as_of: NaiveDate) -> Result<(Vec<String>, DateTime<Utc>, DateTime<Utc>)> {
    let mut metrics: Vec<String> = load_pack()?
        .systems
        .iter()
        .filter(|s| s.source == "wearables")
        .flat_map(|s| s.markers.iter().map(pack::System::marker_key))
        .collect();
    metrics.push(calc::cardio::SBP.into());
    metrics.sort();
    metrics.dedup();
    let until = engine::day_end(as_of);
    let days = engine::STATE_WEARABLE_DAYS.max(calc::cardio::WEARABLE_DAYS);
    Ok((metrics, until - chrono::Duration::days(days), until))
}

/// The hash of a profile's state for a backup's manifest. It counts the findings that the minor rule keeps back
/// as every release before #561 did, so that count changes no hash of an older backup. Any other change of the
/// rules can change one, and the check of that backup then reports the profile. For a minor this hash differs
/// from the `state_hash` that a guardian and an agent see. Only the backup, and the check of one, may call this.
/// The state it stores is the one that shows.
pub async fn backup_hash(conn: &mut PgConnection, profile_id: Uuid, as_of: NaiveDate) -> Result<String> {
    build_state(&mut *conn, profile_id, as_of, None).await?;
    let pack = load_pack()?;
    let ev = engine::evaluate_for_backup(&mut *conn, profile_id, as_of, &pack).await?;
    Ok(state_hash(&body_from(&ev, &pack))?)
}

/// Localized text, unit preference and redaction, applied after hashing (never changes the hash).
/// `identity_mode`: full | pseudonymous | minimal. With `scopes`, sections the scopes do not cover
/// are left out and named in `withheld.by_scope`.
///
/// A group the body names (a pending or corrected row's) hides its lab part; [`render_shown`] shows it.
pub fn render(body: &Value, lang: &str, units: &str, identity_mode: &str, scopes: Option<&Scopes>) -> Result<Value> {
    rendering::render_with(&*load_pack()?, body, lang, units, identity_mode, scopes)
}

/// [`render`], with the groups the body names shown as `groups` says: the reader's own view of them
/// ([`groups_of`]), so a lab reader keeps the lab of a pending or corrected row.
pub fn render_shown(
    body: &Value,
    lang: &str,
    units: &str,
    identity_mode: &str,
    scopes: Option<&Scopes>,
    groups: &ownhealth_core::issuer::GroupsShown,
) -> Result<Value> {
    rendering::render_shown(&*load_pack()?, body, lang, units, identity_mode, scopes, groups)
}

/// ok | watch | out | stale | nodata
pub async fn status_word(
    conn: &mut PgConnection,
    profile_id: Uuid,
    alias_group: &str,
    as_of: NaiveDate,
) -> Result<&'static str> {
    let pack = load_pack()?;
    let ev = engine::evaluate(conn, profile_id, as_of, &pack, None, Some(alias_group)).await?;
    Ok(ev.marker(alias_group).map_or("nodata", |m| m.status))
}

/// [`status_word`] of one reading: the group's status with the readings up to and including that
/// reading only (restricted to `categories` when given, so hidden-category readings never change
/// a visible point's status), so an earlier reading of a day never shows the status a later one of
/// the day sets.
pub async fn status_word_through(
    conn: &mut PgConnection,
    profile_id: Uuid,
    alias_group: &str,
    as_of: NaiveDate,
    through: engine::Cutoff,
    categories: Option<&[&str]>,
) -> Result<&'static str> {
    let pack = load_pack()?;
    let ev = engine::evaluate_through(
        conn,
        profile_id,
        as_of,
        &pack,
        None,
        Some(alias_group),
        Some(through),
        categories,
    )
    .await?;
    Ok(ev.marker(alias_group).map_or("nodata", |m| m.status))
}

/// The "Health at a glance" page data (ui `Dashboard` type), without `review_open`: the API adds the
/// count of the review items the reader sees, which depends on the reader's grant.
pub async fn dashboard(
    conn: &mut PgConnection,
    profile_id: Uuid,
    as_of: NaiveDate,
    lang: &str,
    scopes: &Scopes,
) -> Result<Value> {
    let (body, ev) = build_with_evaluation(&mut *conn, profile_id, as_of, None).await?;
    let pack = load_pack()?;
    glance::build_dashboard(conn, &ev, &body, &pack, lang, scopes).await
}

/// mcp.md 5.6 `data`. An unknown drug is `Error::NotFound` (never "no interaction").
pub async fn check_drug(
    conn: &mut PgConnection,
    profile_id: Uuid,
    drug: &str,
    scopes: &Scopes,
    lang: &str,
    as_of: Option<NaiveDate>,
) -> Result<Value> {
    let on = DrugDay::Now(as_of.unwrap_or_else(today_utc));
    drugs::check_drug(conn, profile_id, drug, scopes, lang, on).await
}

/// es/en generic or brand name, or a CPIC drug id, to `{cpic_drug_id, name}`; None when unknown.
pub async fn resolve_drug(_conn: &mut PgConnection, name: &str) -> Result<Option<Value>> {
    Ok(drugs::resolve(&*load_pack()?, cpic_snapshot()?, name))
}

/// `resolve_drug` without a connection: the table is the bundled pack and CPIC snapshot.
pub fn lookup_drug(name: &str) -> Result<Option<Value>> {
    Ok(drugs::resolve(&*load_pack()?, cpic_snapshot()?, name))
}

/// For a drug name the table does not know: how many drugs it covers and up to three close names
/// (`drugs::unknown_drug_help`), so a person or an agent sees what to type instead.
pub fn unknown_drug_help(name: &str) -> Result<(usize, Vec<String>)> {
    Ok(drugs::unknown_drug_help(&*load_pack()?, name))
}

/// The `db_versions` a drug check names (`{"cpic": <snapshot date>, "cpic_sha256": <snapshot hash>}`),
/// also for a drug the table does not know: a "not assessed" answer still says which data it was not
/// found in, by the same date and hash a found drug's answer names.
pub fn drug_db_versions() -> Result<Value> {
    let retrieved = cpic_snapshot()?
        .get("retrieved")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Ok(json!({ "cpic": retrieved, "cpic_sha256": cpic_snapshot_sha256() }))
}

/// The installed pack for `GET /api/rules`: version, hash and every rule with its citation.
pub fn rules_summary() -> Result<Value> {
    const KEEP: [&str; 10] = [
        "id",
        "kind",
        "file",
        "system",
        "match",
        "window_days",
        "cite",
        "basis",
        "note",
        "verify",
    ];
    let pack = load_pack()?;
    let snap = cpic_snapshot()?;
    let rules: Vec<Value> = pack
        .rules
        .iter()
        .map(|r| {
            Value::Object(
                KEEP.iter()
                    .filter_map(|k| r.get(*k).map(|v| (k.to_string(), v.clone())))
                    .collect(),
            )
        })
        .collect();
    Ok(json!({
        "version": pack.version,
        "sha256": pack.sha256,
        "systems": pack.systems.iter().map(|s| json!({"key": s.key, "file": s.file, "name": s.names, "source": s.source})).collect::<Vec<_>>(),
        "rules": rules,
        "cpic": {
            "source": snap.get("source"),
            "license": snap.get("license"),
            "retrieved": snap.get("retrieved"),
            "sha256": cpic_snapshot_sha256(),
        },
    }))
}

/// Job `state.rebuild`: one profile, or every profile not deceased, as of today (or `as_of`). A
/// rebuild with an unchanged hash writes nothing new.
pub async fn rebuild(ctx: &JobContext, payload: &Value) -> std::result::Result<Value, JobError> {
    let bad = |e: String| JobError::permanent(format!("bad payload: {e}"));
    let present = |k: &str| payload.get(k).filter(|v| pack::truthy(v));
    let as_of = match present("as_of") {
        Some(v) => NaiveDate::parse_from_str(&pack::text(v), "%Y-%m-%d")
            .map_err(|_| bad(format!("Invalid isoformat string: '{}'", pack::text(v))))?,
        None => today_utc(),
    };
    let pid = match present("profile_id") {
        Some(v) => Some(Uuid::parse_str(&pack::text(v)).map_err(|e| bad(e.to_string()))?),
        None => None,
    };
    let ids: Vec<Uuid> = match pid {
        Some(p) => vec![p],
        None => sqlx::query_scalar("select id from profile where not deceased order by id")
            .fetch_all(&ctx.pool)
            .await
            .map_err(Error::from)?,
    };
    let mut hashes = Map::new();
    for id in ids {
        // Each profile is read from one snapshot and stored only if no newer state was stored
        // since (#375): a rebuild that read before a correction committed never overwrites the state
        // a later reader stored from it. It runs again instead, and reads the correction.
        let mut tx = begin_profile_read(&ctx.pool).await?;
        let (body, _) = evaluate_state(&mut tx, id, as_of, None).await?;
        match store_snapshot(&mut tx, id, &body, &*load_pack().map_err(Error::from)?).await {
            Ok(_) => tx.commit().await.map_err(Error::from)?,
            Err(Error::Db(e)) if serialization_failure(&e) => {
                tx.rollback().await.map_err(Error::from)?;
                return Err(JobError::retry(format!(
                    "profile {id}: a newer state was stored while this one was read; reading again"
                )));
            }
            Err(e) => return Err(e.into()),
        }
        hashes.insert(id.to_string(), body.get("state_hash").cloned().unwrap_or(Value::Null));
    }
    Ok(json!({"as_of": engine::iso(as_of), "profiles": hashes.len(), "hashes": hashes}))
}

/// The transaction a rebuild reads one profile in and stores its state from: REPEATABLE READ, so
/// [`store_snapshot`] is refused (40001) when another writer stored the day's state after this read
/// began, including when a later rebuild found that state unchanged and wrote nothing (#469).
pub async fn begin_profile_read(pool: &sqlx::PgPool) -> Result<Transaction<'static, Postgres>> {
    Ok(pool.begin_with("begin isolation level repeatable read").await?)
}

/// Postgres refused a write in a REPEATABLE READ transaction because another one changed the row
/// after this one's snapshot began (SQLSTATE 40001).
fn serialization_failure(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .and_then(|d| d.code())
        .is_some_and(|c| c == "40001")
}

fn rebuild_job(ctx: JobContext, job: Job) -> BoxFuture<'static, jobs::HandlerResult> {
    Box::pin(async move { rebuild(&ctx, &job.payload).await.map(Some) })
}

/// Register lane E's job handler (`state.rebuild`). Lane E has no demo data of its own.
pub fn register() {
    jobs::register_handler("state.rebuild", rebuild_job);
}
