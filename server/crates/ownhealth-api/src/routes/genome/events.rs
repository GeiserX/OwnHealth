//! `GET /api/profiles/{p}/genome/events`: the ClinVar diff's history for one profile (genomics.md 9),
//! newest first, `read:genome`. Events of a genome whose file was retracted are gone, as its findings are.
//!
//! The reader's own gate decides what each event shows: the gene, the VariationID and both
//! classifications only when the sensitive switch and read:sensitive open it and the minor rule does
//! not hold it. Otherwise the event reads "a withheld result changed", with nothing that names it, and
//! is counted in `withheld`. One audit row per read, identifiers only.
//!
//! The response includes comparison state and basis for each retained dataset. The aggregate
//! release is the newest compared release among current datasets. The weekly flag reflects the
//! household's ClinVar schedule. The rerun text shows how to make the call again in OwnGenome.

use axum::Router;
use axum::extract::{Path, State};
use axum::routing::get;
use chrono::{DateTime, Utc};
use ownhealth_core::Runtime;
use ownhealth_core::access::Principal;
use ownhealth_core::audit::write_audit_at;
use ownhealth_core::pyjson::py_isoformat_utc;
use ownhealth_genome::clinvar::{Before, EventText, list_dataset_comparisons, one_line_each, rerun_text, summary};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{event, gate};
use crate::extract::Caller;
use crate::routes::auth::{R, ok};

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    dataset_id: Uuid,
    variation_id: i64,
    kind: String,
    gene: Option<String>,
    sensitive: bool,
    adult_onset: bool,
    carrier: bool,
    old: sqlx::types::Json<Value>,
    new: sqlx::types::Json<Value>,
    release_from: Option<String>,
    release_to: String,
    alerted: bool,
    fact_id: Option<String>,
    created_at: DateTime<Utc>,
    assay: String,
}

fn class(v: &Value) -> Option<&'static str> {
    match v.get("class").and_then(Value::as_str)? {
        "plp" => Some("plp"),
        "vus" => Some("vus"),
        "conflicting" => Some("conflicting"),
        "blb" => Some("blb"),
        _ => Some("other"),
    }
}

/// `GET /profiles/{p}/genome/events` for one principal.
pub async fn events(rt: &Runtime, principal: &Principal, p: &str) -> R<Value> {
    let mut tx = rt.pool.begin().await?;
    // The events and comparison states describe the same snapshot even during a weekly check.
    sqlx::query("set transaction isolation level repeatable read")
        .execute(&mut *tx)
        .await?;
    let read_at = sqlx::query_scalar("select now()").fetch_one(&mut *tx).await?;
    let perm = Caller(principal.clone())
        .require(&mut tx, p, Some("read:genome"), None)
        .await?;
    let gate = gate(rt, &mut tx, &perm, principal).await?;
    // An event that rests on a finding the person withdrew leaves this list until a restore, as on MCP.
    let on_file = ownhealth_genome::withdrawal::on_file(&mut tx).await?;
    let mut ask = ownhealth_genome::withdrawal::without_jit(&mut tx).await?;
    let mut rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select e.id, e.dataset_id, e.variation_id, e.kind, e.gene, e.sensitive, e.adult_onset, e.carrier, e.old, e.new, \
         e.release_from, e.release_to, e.alerted, e.fact_id, e.created_at, d.assay from genome_event e \
         join genome_dataset d on d.id = e.dataset_id and d.profile_id = e.profile_id \
         where e.profile_id = $1 and d.status in ('current', 'superseded') \
         and not exists (select 1 from document doc where doc.id = d.document_id and doc.status = 'retracted') \
         and not {} and not {} \
         order by e.created_at desc, e.release_to desc, e.variation_id, e.id",
        ownhealth_genome::withdrawal::withdrawn_event_sql("e", "null", on_file, gate.minor),
        ownhealth_genome::clinvar::other_reader_sql("e", gate.minor)
    )))
    .bind(perm.profile.id)
    .fetch_all(&mut *ask)
    .await?;
    ownhealth_genome::withdrawal::jit_as_before(ask).await?;
    // a line for a hidden change would say that there is one: a child's list leaves it out
    rows.retain(|r| !(gate.minor && (r.sensitive || r.adult_onset || r.carrier)));
    one_line_each(&mut rows, |r| {
        let of = (r.dataset_id, r.variation_id, r.release_to.clone());
        (of, (!r.alerted, r.fact_id.clone(), r.id))
    });
    let mut withheld_sensitive = 0;
    let mut out = Vec::new();
    for r in &rows {
        let reason = (r.sensitive && !gate.sensitive).then_some("sensitive");
        let unconfirmed = matches!(r.assay.as_str(), "chip" | "chip_imputed");
        let old = class(&r.old.0).map(|c| Before {
            class: c,
            stars: r
                .old
                .0
                .get("stars")
                .and_then(Value::as_i64)
                .and_then(|s| i16::try_from(s).ok()),
        });
        let new_stars = r
            .new
            .0
            .get("stars")
            .and_then(Value::as_i64)
            .and_then(|s| i16::try_from(s).ok());
        let text = EventText {
            gene: r.gene.as_deref(),
            old: old.as_ref(),
            new_class: class(&r.new.0).unwrap_or("other"),
            new_stars: new_stars.unwrap_or(0),
            withheld: reason.is_some(),
            unconfirmed,
            not_in_previous_release: r.old.0.get("in_previous_release") == Some(&Value::Bool(false)),
        };
        let mut e = json!({
            "id": r.id,
            "release_from": r.release_from,
            "release_to": r.release_to,
            "unconfirmed": unconfirmed,
            "created_at": py_isoformat_utc(&r.created_at),
            "text": ownhealth_core::langs::per_lang(|l| json!(summary(&text, l))),
        });
        match reason {
            Some(why) => {
                withheld_sensitive += 1;
                e["withheld"] = json!(why);
            }
            None => {
                e["dataset_id"] = json!(r.dataset_id);
                e["alerted"] = json!(r.alerted);
                e["kind"] = json!(r.kind);
                e["gene"] = json!(r.gene);
                e["variation_id"] = json!(r.variation_id);
                e["old"] = r.old.0.clone();
                e["new"] = r.new.0.clone();
            }
        }
        out.push(e);
    }
    let withheld = json!({"sensitive": withheld_sensitive, "minor_rule": i64::from(gate.minor)});
    let datasets = list_dataset_comparisons(&mut tx, perm.profile.id, gate.minor).await?;
    let release = datasets
        .iter()
        .filter(|d| d.lifecycle == "current")
        .filter_map(|d| d.last_compared_release)
        .max();
    let datasets_json: Vec<Value> = datasets
        .iter()
        .map(|d| {
            json!({
                "id": d.id,
                "assay": d.assay,
                "imported_at": py_isoformat_utc(&d.imported_at),
                "lifecycle": d.lifecycle,
                "facts_release": d.facts_release,
                "last_compared_release": d.last_compared_release.map(|x| x.to_string()),
                "state": d.state,
                "basis": d.basis,
                "starts_release": d.starts_release.map(|x| x.to_string()),
                "starts_next": d.starts_next,
                "src": d.src,
            })
        })
        .collect();
    let weekly: bool = sqlx::query_scalar(
        "select exists (select 1 from source where household_id = $1 and kind = 'clinvar' and enabled)",
    )
    .bind(perm.profile.household_id)
    .fetch_one(&mut *tx)
    .await?;
    let mut a = event(principal, &perm, "read", "GET /api/profiles/{p}/genome/events");
    a.resource_type = Some("genome_event".into());
    a.resource_ids = Some(rows.iter().map(|r| r.id.to_string()).collect());
    a.src_ids = Some(datasets.iter().map(|d| d.src.clone()).collect());
    a.rows_out = i32::try_from(rows.len()).ok();
    a.withheld = Some(withheld.clone());
    tx.commit().await?;
    // The audit chain must append at read committed and uses the start time of the read.
    let mut audit = rt.pool.begin().await?;
    write_audit_at(&mut audit, &a, Some(read_at)).await?;
    audit.commit().await?;
    Ok(json!({
        "events": out,
        "datasets": datasets_json,
        "withheld": withheld,
        "release": release.map(|d| d.to_string()),
        "weekly": weekly,
        "rerun": ownhealth_core::langs::per_lang(|l| json!(rerun_text(l))),
    }))
}

async fn genome_events(State(rt): State<Runtime>, Caller(c): Caller, Path(p): Path<String>) -> R {
    ok(events(&rt, &c, &p).await?)
}

pub fn router() -> Router<Runtime> {
    Router::new().route("/profiles/{p}/genome/events", get(genome_events))
}
