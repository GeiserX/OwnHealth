use std::collections::BTreeSet;

use chrono::{DateTime, NaiveTime, TimeZone, Utc};
use ownhealth_core::access::Permission;
use ownhealth_core::notes::{keep_note_evidence, replace_value_note};
use ownhealth_core::observations::{
    CommitOptions, EffectivePrecision, EffectiveTiming, Observation, ObservationIn, SENSITIVITY, category_scope,
    commit_observation, correct_observation, get_observation_for_profile, retract_observation,
};
use ownhealth_core::provenance::{SrcIn, SrcRef, create_src};
use ownhealth_core::records::{
    self, RecordIn, RecordOptions, add_record, editable_fields, get_record_for_profile, prepare_record_patch,
    retract_record, supersede_record_with_decision,
};
use ownhealth_core::review::{ChangeCheck, ChangeDraft, McpChange, ReplacedNote};
use ownhealth_ingest_structured::manual;
use ownhealth_normalize::{
    DerivedIdentity, RowIn, SMOKING, SMOKING_LOINC, apply_derived_identity, normalize_correction_edited, normalize_row,
    parse_value, report_provider,
};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use super::{
    CLINICAL_SCOPE, document_visible, handle, observation_access, observation_timing, unknown, visible_note_source_ids,
    wire_category,
};
use crate::tools::ToolResult;
use crate::tools::change::{self, AppliedChange, ChangeContext, ChangeDomain, PreparedChange, ReviewContext};
use crate::v2_contract as v2;

// The review queue is the only write path for these kinds, including additions.
pub(in crate::tools) const DOMAINS: &[&ChangeDomain] = &[
    &clinical_domain("condition", || clinical_schema("condition")),
    &clinical_domain("medication", || clinical_schema("medication")),
    &clinical_domain("allergy", || clinical_schema("allergy")),
    &clinical_domain("immunization", || clinical_schema("immunization")),
    &clinical_domain("procedure", || clinical_schema("procedure")),
    &clinical_domain("visit", || clinical_schema("visit")),
    &ChangeDomain {
        kind: "observation",
        available: |perm| perm.can("write") && observation_access(perm),
        fields_schema: observation_schema,
        ..clinical_domain("observation", observation_schema)
    },
];

/// The fields a new record of each kind cannot do without; a correction stays a partial patch.
pub(in crate::tools) const ADD_REQUIRED: [(&str, &[&str]); 7] = [
    ("condition", &["text"]),
    ("medication", &["name"]),
    ("allergy", &["substance"]),
    ("immunization", &["vaccine"]),
    ("procedure", &["text"]),
    ("visit", &["period_start"]),
    ("observation", &["name", "value", "timing", "category"]),
];

/// A new record names every field it needs, each missing one by its path.
fn check_add_required(draft: &ChangeDraft) -> ToolResult<()> {
    if draft.target.is_some() {
        return Ok(());
    }
    let fields = draft.fields.as_ref();
    let required = ADD_REQUIRED
        .iter()
        .find(|(kind, _)| *kind == draft.record_kind)
        .map_or(&[][..], |(_, fields)| *fields);
    if let Some(missing) = required
        .iter()
        .find(|field| fields.and_then(|f| f.get(**field)).is_none_or(Value::is_null))
    {
        let kind = draft.record_kind.replace('_', " ");
        return Err(v2::bad_input_at(
            &format!("fields.{missing}"),
            &format!("required to add a {kind} (needs {})", required.join(", ")),
            None,
        )
        .into());
    }
    Ok(())
}

const fn clinical_domain(kind: &'static str, schema: fn() -> Value) -> ChangeDomain {
    ChangeDomain {
        kind,
        available: |perm| perm.can("write") && perm.has(CLINICAL_SCOPE),
        action: |_| "write",
        fields_schema: schema,
        authorize: |conn, ctx, draft| {
            Box::pin(async move {
                authorize(conn, ctx, draft).await?;
                Ok(())
            })
        },
        prepare: |conn, ctx, mut draft| {
            Box::pin(async move {
                // the note the agent read guards the change; the stored patch keeps only the note
                let note_id = draft.fields.as_mut().and_then(|fields| fields.shift_remove("note_id"));
                let (candidate, before, note, judged) = prepare(conn, ctx, &draft, note_id.as_ref()).await?;
                let replaces_note = draft
                    .fields
                    .as_ref()
                    .is_some_and(|fields| fields.contains_key("note"))
                    .then(|| ReplacedNote {
                        note: note.as_ref().map(|note| note.id),
                    });
                // a new name also drops the old codes and ingredient: the card shows it
                let cleared = cleared_identity(&draft, candidate.old.as_ref());
                let sources = procedure_sources(&draft, candidate.old.as_ref());
                let sensitive = candidate.sensitive
                    || note.as_ref().is_some_and(|note| note.sensitive)
                    || change::sources_require_sensitive_review(conn, ctx.permission, &sources).await?;
                if let Some(old) = &candidate.old
                    && !draft.based_on.iter().any(|source| source == old.src())
                {
                    // The review screen checks these sources before showing the previous fields.
                    draft.based_on.push(old.src().into());
                }
                // the checks for a date no pregnancy covers, stored beside the others only when they
                // differ: the review card picks one of the two when it is read (issue 522)
                let unassessed_checks = (judged.unassessed != judged.stored).then_some(judged.unassessed);
                Ok(PreparedChange {
                    document: candidate.label,
                    sources,
                    shown_checks: Some(judged.shown),
                    payload: McpChange {
                        draft,
                        category: candidate.scope.into(),
                        sensitive,
                        manage: false,
                        checks: judged.stored,
                        previous_fields: before,
                        next_fields: (!cleared.is_empty()).then_some(cleared),
                        required_documents: Vec::new(),
                        replaces_note,
                        unassessed_checks,
                    },
                })
            })
        },
        apply: |conn, ctx, change| Box::pin(apply(conn, ctx, change)),
    }
}

fn text_schema(max: usize, nullable: bool) -> Value {
    json!({
        "type": if nullable { json!(["string", "null"]) } else { json!("string") },
        "minLength": 1,
        "maxLength": max,
    })
}

fn date_schema(nullable: bool, format: &str) -> Value {
    json!({
        "type": if nullable { json!(["string", "null"]) } else { json!("string") },
        "format": format,
    })
}

fn clinical_schema(kind: &str) -> Value {
    let mut properties = Map::new();
    for field in editable_fields(kind).into_iter().flatten() {
        let schema = match field {
            "sensitivity" => json!({"type": "array", "uniqueItems": true, "items": {"enum": SENSITIVITY}}),
            "effective_at" | "period_end" => date_schema(true, "date-time"),
            "period_start" => date_schema(false, "date-time"),
            "onset" | "abatement" | "started" | "stopped" | "occurred" | "performed" | "decision_on" => {
                date_schema(true, "date")
            }
            "text" | "name" | "substance" | "vaccine" | "clinical_status" | "verification_status" => {
                text_schema(500, false)
            }
            "kind" => json!({"enum": ["medication", "supplement"]}),
            "med_status" => json!({"enum": ["active", "stopped", "on_hold"]}),
            "decision" => json!({"enum": ["keep", "stop", "do_not_repurchase", null]}),
            "criticality" => json!({"enum": ["low", "high", "unable-to-assess", null]}),
            "visit_status" => json!({"enum": ["planned", "completed", "cancelled", null]}),
            "dose_number" => json!({"type": ["integer", "null"]}),
            "schedule" => json!({
                "type": ["object", "null"],
                "description": "When it is taken: days of the week, in order from mon to sun, and times of day (24-hour HH:MM), earliest first. Give days, times or both. A new schedule_text does not change it: give this too, or null to clear it.",
                "additionalProperties": false,
                "properties": {
                    "days": {"type": "array", "uniqueItems": true, "items": {"enum": ownhealth_core::records::WEEKDAYS}},
                    "times": {"type": "array", "uniqueItems": true, "maxItems": 12,
                              "items": {"type": "string", "pattern": "^([01][0-9]|2[0-3]):[0-5][0-9]$"}},
                },
            }),
            "codes" => json!({
                "type": ["array", "null"],
                "items": {
                    "type": "object", "required": ["code"], "additionalProperties": false,
                    "properties": {"code": text_schema(500, false), "system": text_schema(500, true), "display": text_schema(500, true)},
                }
            }),
            _ => text_schema(500, true),
        };
        properties.insert(field.into(), schema);
    }
    if kind == "medication" {
        properties.insert(
            "label_document_id".into(),
            json!({"anyOf": [v2::id_schema(), {"type": "null"}]}),
        );
    }
    json!({"type": "object", "properties": properties, "additionalProperties": false})
}

fn observation_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": text_schema(200, false),
            "value": {"type": "string", "minLength": 1, "maxLength": 100,
                      "description": "The value as printed, as a string: \"124\", \"<5\"."},
            "unit": text_schema(50, true),
            "category": {"enum": ["lab", "vital", "wearable"]},
            "timing": {"description": "When it was measured: {\"date\": \"YYYY-MM-DD\"} or {\"effective_at\": \"RFC 3339 date-time\"}.", "oneOf": [
                {"type": "object", "required": ["date"], "properties": {"date": date_schema(false, "date")}, "additionalProperties": false},
                {"type": "object", "required": ["effective_at"], "properties": {"effective_at": date_schema(false, "date-time")}, "additionalProperties": false},
            ]},
            "loinc": {"type": ["string", "null"], "pattern": v2::LOINC_PATTERN,
                      "description": "LOINC code, with or without the LOINC: prefix (8480-6 or LOINC:8480-6)."},
            "value_code": text_schema(40, true),
            "range": {
                "type": ["string", "null"],
                "pattern": r"\S",
                "minLength": 1,
                "maxLength": 80,
                "description": "The lab's printed reference range, as printed (e.g. '70 - 100' or '< 200'). Left out: the stored range stays. null: the range is cleared.",
            },
            "flag": {
                "type": ["string", "null"],
                "pattern": r"\S",
                "minLength": 1,
                "maxLength": 10,
                "description": "The lab's printed flag beside the value (e.g. 'H', 'L', '*'). Left out: the stored flag stays, unless the value or the unit changes, which clears it (it was printed beside the old value). null: the flag is cleared.",
            },
            "note": text_schema(500, true),
            "note_id": {"type": ["string", "null"], "maxLength": 80,
                        "description": "With note, when list_records showed this reading a note: its fields.note_id. \
    The change is refused as stale_version if that note changed since."},
        },
        "additionalProperties": false
    })
}

enum Target {
    Clinical { id: Uuid, row: Map<String, Value> },
    Observation(Box<Observation>),
}

impl Target {
    fn id(&self) -> Uuid {
        match self {
            Self::Clinical { id, .. } => *id,
            Self::Observation(row) => row.id,
        }
    }

    fn status(&self) -> &str {
        match self {
            Self::Clinical { row, .. } => row["status"].as_str().unwrap_or_default(),
            Self::Observation(row) => &row.status,
        }
    }

    fn scope(&self) -> &'static str {
        match self {
            Self::Clinical { .. } => CLINICAL_SCOPE,
            Self::Observation(row) => category_scope(&row.category),
        }
    }

    fn sensitive(&self) -> bool {
        match self {
            Self::Clinical { row, .. } => has_labels(row.get("sensitivity")),
            Self::Observation(row) => !row.sensitivity.is_empty(),
        }
    }

    fn src(&self) -> &str {
        match self {
            Self::Clinical { row, .. } => row["src_id"].as_str().unwrap_or_default(),
            Self::Observation(row) => &row.src_id,
        }
    }
}

fn procedure_sources(draft: &ChangeDraft, target: Option<&Target>) -> Vec<String> {
    target
        .filter(|_| draft.record_kind == "procedure")
        .map(|target| target.src().to_owned())
        .into_iter()
        .collect()
}

fn has_labels(value: Option<&Value>) -> bool {
    value.and_then(Value::as_array).is_some_and(|labels| !labels.is_empty())
}

fn category_from_input(category: &str) -> Option<&'static str> {
    match category {
        "lab" => Some("laboratory"),
        "vital" => Some("vital-signs"),
        "wearable" => Some("activity"),
        _ => None,
    }
}

fn observation_category(draft: &ChangeDraft, previous: Option<&Observation>) -> ToolResult<String> {
    let requested = draft
        .fields
        .as_ref()
        .and_then(|f| f.get("category"))
        .and_then(Value::as_str);
    let category = match (requested, previous) {
        (Some(requested), Some(old)) if requested == wire_category(&old.category) => old.category.as_str(),
        (Some(requested), _) => category_from_input(requested).ok_or_else(|| {
            v2::bad_input_at(
                "fields.category",
                "is not an accepted value",
                Some(&[json!("lab"), json!("vital"), json!("wearable")]),
            )
        })?,
        (None, Some(old)) => old.category.as_str(),
        (None, None) => {
            return Err(v2::bad_input_at(
                "fields.category",
                "required to add an observation",
                Some(&[json!("lab"), json!("vital"), json!("wearable")]),
            )
            .into());
        }
    };
    Ok(category.into())
}

async fn resolve_target_id(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    kind: &str,
    table: &str,
    wanted: &str,
) -> ToolResult<Uuid> {
    if ctx.principal.identity_mode == "full" {
        return Uuid::parse_str(wanted).map_err(|_| unknown().into());
    }
    let ids: Vec<Uuid> = sqlx::query_scalar(AssertSqlSafe(format!("select id from {table} where profile_id = $1")))
        .bind(ctx.permission.profile.id)
        .fetch_all(conn)
        .await?;
    ids.into_iter()
        .find(|id| handle(&ctx.runtime.settings.secret_key, ctx.principal, kind, *id) == wanted)
        .ok_or_else(|| unknown().into())
}

async fn target(conn: &mut PgConnection, ctx: &ChangeContext<'_>, draft: &ChangeDraft) -> ToolResult<Option<Target>> {
    let Some(wanted) = &draft.target else { return Ok(None) };
    let kind = draft.record_kind.as_str();
    let perm = ctx.permission;
    let table = if kind == "observation" {
        "observation"
    } else {
        records::table_of(kind)?
    };
    let id = resolve_target_id(conn, ctx, kind, table, &wanted.id).await?;
    let target = if kind == "observation" {
        let row = get_observation_for_profile(conn, perm.profile.id, id)
            .await?
            .ok_or_else(unknown)?;
        Target::Observation(Box::new(row))
    } else {
        let row = get_record_for_profile(conn, kind, id, perm.profile.id, perm.may_read_sensitive(CLINICAL_SCOPE))
            .await?
            .ok_or_else(unknown)?;
        if kind == "procedure" && !change::record_is_available(conn, &row).await? {
            return Err(unknown().into());
        }
        Target::Clinical { id, row }
    };
    if target.status() == "provisional"
        || !perm.has(target.scope())
        || (target.sensitive() && !perm.may_read_sensitive(target.scope()))
        || !change::review_sources_visible(conn, perm, &[target.src().into()]).await?
    {
        return Err(unknown().into());
    }
    Ok(Some(target))
}

async fn label_document(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<Option<Uuid>> {
    let Some(label) = draft
        .fields
        .as_ref()
        .and_then(|f| f.get("label_document_id"))
        .and_then(Value::as_str)
    else {
        return Ok(None);
    };
    // the catalogue's doc_id, a record's label_document_ids entry, or (full mode) the document id
    let id = super::super::doc_ref::one_visible(
        conn,
        &ctx.runtime.settings.secret_key,
        ctx.principal,
        ctx.permission,
        label,
    )
    .await?;
    Ok(Some(id.ok_or_else(unknown)?))
}

struct Authorized {
    old: Option<Target>,
    scope: &'static str,
    sensitive: bool,
    label: Option<Uuid>,
}

async fn authorize(conn: &mut PgConnection, ctx: &ChangeContext<'_>, draft: &ChangeDraft) -> ToolResult<Authorized> {
    check_add_required(draft)?;
    let observation = draft.record_kind == "observation";
    let perm = ctx.permission;
    if !perm.can("write")
        || !if observation {
            observation_access(perm)
        } else {
            perm.has(CLINICAL_SCOPE)
        }
    {
        return Err(if !perm.can("write") && !observation {
            v2::scope_missing_on(perm, &[CLINICAL_SCOPE, v2::WRITE_GRANT])
        } else if !perm.can("write") {
            v2::scope_missing_on(perm, &[v2::WRITE_GRANT])
        } else if observation {
            v2::scope_missing_for(super::OBSERVATION_SCOPES, super::OBSERVATION_SCOPES, true)
        } else {
            v2::scope_missing_on(perm, &[CLINICAL_SCOPE])
        }
        .into());
    }
    let old = target(conn, ctx, draft).await?;
    let old_observation = match &old {
        Some(Target::Observation(row)) => Some(row.as_ref()),
        _ => None,
    };
    let scope = if observation {
        category_scope(&observation_category(draft, old_observation)?)
    } else {
        CLINICAL_SCOPE
    };
    let sensitive = old.as_ref().is_some_and(Target::sensitive)
        || has_labels(draft.fields.as_ref().and_then(|fields| fields.get("sensitivity")));
    if !perm.has(scope) || (sensitive && !perm.may_read_sensitive(scope)) {
        // a sensitive record or label needs read:sensitive on top of the category's scope
        let needs: &[&str] = if sensitive {
            &[scope, "read:sensitive"]
        } else {
            &[scope]
        };
        return Err(v2::scope_missing_on(perm, needs).into());
    }
    let label = label_document(conn, ctx, draft).await?;
    Ok(Authorized {
        old,
        scope,
        sensitive,
        label,
    })
}

/// The journal note `list_records` showed as an observation's `fields.note`: the newest current
/// journal note on its source that the caller may read. A note correction replaces this one note and
/// no other; notes of other kinds stay listed in `note_ids` only.
struct ShownNote {
    id: Uuid,
    body: String,
    sensitive: bool,
}

async fn shown_note(conn: &mut PgConnection, perm: &Permission, src: &str) -> ToolResult<Option<ShownNote>> {
    if !perm.has("read:summary") {
        return Ok(None);
    }
    let notes: Vec<(Uuid, String, String, bool)> = sqlx::query_as(
        "select id, body, src_id, sensitivity <> '{}' from note \
         where profile_id = $1 and attach_to = $2 and src_id is not null and status = 'current' \
         and kind = 'journal' and ($3 or sensitivity = '{}') order by recorded_at desc, id",
    )
    .bind(perm.profile.id)
    .bind(src)
    .bind(perm.may_read_sensitive("read:summary"))
    .fetch_all(&mut *conn)
    .await?;
    let ids: Vec<_> = notes.iter().map(|note| note.2.clone()).collect();
    let majority = ownhealth_core::access::majority(conn, perm.profile.household_id).await?;
    let policy = crate::gate::genome_gate(perm, ownhealth_core::access::today(), majority);
    let visible = visible_note_source_ids(conn, perm, policy, &ids).await?;
    Ok(notes
        .into_iter()
        .find(|note| visible.contains(&note.2))
        .map(|(id, body, _, sensitive)| ShownNote { id, body, sensitive }))
}

async fn prepare(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
    note_id: Option<&Value>,
) -> ToolResult<(Authorized, Map<String, Value>, Option<ShownNote>, JudgedChecks)> {
    let auth = authorize(conn, ctx, draft).await?;
    check_version(ctx, draft, auth.old.as_ref())?;
    let changes_note = draft.fields.as_ref().is_some_and(|fields| fields.contains_key("note"));
    let note_id = note_id.filter(|id| !id.is_null());
    if note_id.is_some() && !changes_note {
        return Err(v2::bad_input_at("fields.note_id", "only goes with fields.note", None).into());
    }
    let mut note = None;
    let before = match &auth.old {
        Some(Target::Clinical { row, .. }) => {
            let mut before = Map::new();
            for key in editable_fields(&draft.record_kind)? {
                if let Some(value) = row.get(key) {
                    before.insert(key.into(), value.clone());
                }
            }
            before
        }
        Some(Target::Observation(row)) if auth.scope == category_scope(&row.category) => {
            let mut before = observation_previous(row);
            if changes_note {
                note = shown_note(conn, ctx.permission, &row.src_id).await?;
                if let Some(shown) = &note {
                    before.insert("note".into(), json!(shown.body));
                }
            }
            before
        }
        _ => Map::new(),
    };
    let mut checks = JudgedChecks::default();
    if changes_note {
        check_shown_note(ctx, note.as_ref(), note_id)?;
    }
    match &draft.fields {
        Some(fields) if draft.record_kind == "observation" => {
            let old = match &auth.old {
                Some(Target::Observation(row)) => Some(row.as_ref()),
                _ => None,
            };
            let input = observation_input(conn, ctx, draft, fields, old).await?;
            let actual = if input.pregnant {
                &input.pregnancy_checks
            } else {
                &input.unassessed_checks
            };
            checks = JudgedChecks {
                shown: if ctx
                    .permission
                    .may_read_sensitive(category_scope(&input.observation.category))
                {
                    actual.clone()
                } else {
                    input.unassessed_checks.clone()
                },
                // the card can only follow the pregnancies of a date the proposal says
                stored: if ownhealth_normalize::change_date(Some(fields), Some(&before)).is_some() {
                    input.pregnancy_checks
                } else {
                    actual.clone()
                },
                unassessed: input.unassessed_checks,
            };
        }
        Some(fields) => {
            clinical_input(ctx, draft, fields, auth.old.as_ref())?;
        }
        None => {}
    }
    Ok((auth, before, note, checks))
}

/// A note change names the note the agent read (`fields.note_id` from `list_records`): the
/// observation's version does not change when a person edits its note, so without it a change based
/// on an older note would replace the newer one.
fn check_shown_note(ctx: &ChangeContext<'_>, shown: Option<&ShownNote>, note_id: Option<&Value>) -> ToolResult<()> {
    let expected = shown.map(|shown| handle(&ctx.runtime.settings.secret_key, ctx.principal, "note", shown.id));
    match (expected, note_id) {
        (None, None) => Ok(()),
        (Some(_), None) => Err(v2::bad_input_at(
            "fields.note_id",
            "is required to change a note list_records shows: send that reading's fields.note_id",
            None,
        )
        .into()),
        (Some(expected), Some(given)) if given.as_str() == Some(expected.as_str()) => Ok(()),
        _ => Err(v2::stale_version().into()),
    }
}

fn check_version(ctx: &ChangeContext<'_>, draft: &ChangeDraft, old: Option<&Target>) -> ToolResult<()> {
    if let (Some(old), Some(wanted)) = (old, &draft.target)
        && (old.status() != "current"
            || wanted.version
                != v2::record_version(
                    &ctx.runtime.settings.secret_key,
                    ctx.principal,
                    &draft.record_kind,
                    old.id(),
                ))
    {
        return Err(v2::stale_version().into());
    }
    Ok(())
}

fn clinical_input(
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
    fields: &Map<String, Value>,
    old: Option<&Target>,
) -> ToolResult<RecordIn> {
    let previous = match old {
        Some(Target::Clinical { row, .. }) => Some(row),
        _ => None,
    };
    let mut patch = fields.clone();
    let label_edit = patch.shift_remove("label_document_id").is_some();
    // A label-only correction still creates a version through the usual record writer.
    if patch.is_empty()
        && label_edit
        && let Some(sensitivity) = previous.and_then(|row| row.get("sensitivity"))
    {
        patch.insert("sensitivity".into(), sensitivity.clone());
    }
    Ok(
        prepare_record_patch(&draft.record_kind, ctx.permission.profile.id, previous, &patch).map_err(|error| {
            match error {
                // the typed model names the field serde could not read
                ownhealth_core::Error::Json(e) => v2::bad_input_at("fields", &e.to_string(), None),
                // an end before its start names both fields
                error @ ownhealth_core::Error::DateRange { .. } => v2::invalid_model(error),
                _ => v2::bad_input_at(
                    "fields",
                    "a value is not valid for this record kind (dates are YYYY-MM-DD, times RFC 3339, text not blank)",
                    None,
                ),
            }
        })?,
    )
}

fn observation_previous(old: &Observation) -> Map<String, Value> {
    Map::from_iter([
        ("name".into(), json!(old.printed_name)),
        ("value".into(), json!(old.printed_value)),
        ("unit".into(), json!(old.printed_unit)),
        ("loinc".into(), json!(old.loinc)),
        ("value_code".into(), json!(old.value_code)),
        ("range".into(), json!(old.printed_ref_range)),
        ("flag".into(), json!(old.printed_flag)),
        ("timing".into(), observation_timing(old)),
        ("category".into(), json!(wire_category(&old.category))),
    ])
}

/// The timing the observation will be stored with: the requested one, else the corrected row's own.
fn timing(value: Option<&Value>, old: Option<&Observation>) -> ToolResult<EffectiveTiming> {
    if let Some(value) = value {
        if let Some(instant) = value["effective_at"]
            .as_str()
            .and_then(v2::instant)
            .filter(|instant| instant.offset().local_minus_utc().abs() <= 14 * 3_600)
        {
            return Ok(EffectiveTiming::exact(instant));
        }
        if let Some(date) = value["date"].as_str().and_then(v2::date) {
            let noon = NaiveTime::from_hms_opt(12, 0, 0).unwrap_or(NaiveTime::MIN);
            return Ok(EffectiveTiming::date_only(
                Utc.from_utc_datetime(&date.and_time(noon)).fixed_offset(),
                date,
            ));
        }
        return Err(v2::bad_input().into());
    }
    let old = old.ok_or_else(v2::bad_input)?;
    Ok(old.timing())
}

fn validate_observation_entry(
    value: &str,
    timing: &EffectiveTiming,
    now: DateTime<Utc>,
    validate_value: bool,
    validate_timing: bool,
) -> ToolResult<()> {
    let future = match timing.precision() {
        EffectivePrecision::Date => timing.calendar_date() > now.date_naive() + chrono::TimeDelta::days(1),
        _ => manual::future(timing.at(), now).is_some(),
    };
    if (validate_value && manual::value_refusal(value).is_some()) || (validate_timing && future) {
        return Err(v2::bad_input().into());
    }
    Ok(())
}

fn ordinal_code(code: &str) -> bool {
    matches!(code, "negative" | "positive" | "not_detected" | "trace")
}

fn smoking_code_matches(value: &str, code: &str) -> bool {
    let Some((_, status)) = SMOKING.iter().find(|(known, _)| *known == code) else {
        return false;
    };
    // The printed value can be localized. When it uses a standardized answer, it must agree.
    !SMOKING.iter().any(|(_, known)| value.eq_ignore_ascii_case(known)) || value.eq_ignore_ascii_case(status)
}

fn range_change_checks(checks: &[ownhealth_core::acceptance::Check]) -> Vec<ChangeCheck> {
    checks
        .iter()
        .filter(|c| !c.ok && c.reason.as_deref() == Some("range_parse"))
        .map(|c| ChangeCheck {
            code: c.reason.clone().unwrap_or_else(|| c.name.clone()),
            severity: "warning".into(),
        })
        .collect()
}

/// The range checks of a proposed observation: the ones stored for a date a pregnancy covers, the ones
/// the proposer is shown, and the ones for any other date, which are all a reader without
/// `read:sensitive` is shown (issue 432).
#[derive(Default)]
struct JudgedChecks {
    stored: Vec<ChangeCheck>,
    shown: Vec<ChangeCheck>,
    unassessed: Vec<ChangeCheck>,
}

/// A proposed observation as it is stored, judged as if no pregnancy were recorded.
struct ObservationInput {
    observation: ObservationIn,
    timing: EffectiveTiming,
    /// Whether a pregnancy recorded now covers its date.
    pregnant: bool,
    /// The checks while a recorded pregnancy covers its date, whether or not one does now.
    pregnancy_checks: Vec<ChangeCheck>,
    /// The checks of a judgement without a recorded pregnancy, the same inside and outside one:
    /// what a reader without `read:sensitive` is shown (issue 432). A new entry has none.
    unassessed_checks: Vec<ChangeCheck>,
}

async fn observation_input(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
    fields: &Map<String, Value>,
    old: Option<&Observation>,
) -> ToolResult<ObservationInput> {
    let timing = timing(fields.get("timing"), old)?;
    let category = observation_category(draft, old)?;
    let mut merged = old.map_or_else(Map::new, observation_previous);
    merged.extend(fields.clone());
    let text = |key: &str| merged.get(key).and_then(Value::as_str);
    let edited = |key: &str| fields.contains_key(key);
    let required_text = |key: &str| {
        text(key)
            .map(|value| if edited(key) { value.trim() } else { value })
            .filter(|value| !value.trim().is_empty())
    };
    let missing = |key: &str| v2::bad_input_at(&format!("fields.{key}"), "required for a new observation", None);
    let name = required_text("name").ok_or_else(|| missing("name"))?;
    let value = required_text("value").ok_or_else(|| missing("value"))?;
    let unit = text("unit")
        .map(|unit| if edited("unit") { unit.trim() } else { unit })
        .filter(|unit| !unit.is_empty());
    // propose_change normalizes supplied codes before queuing. An inherited code belongs to
    // the imported row and must not turn an unrelated correction into a code change.
    let loinc = text("loinc");
    // A method the old unit's note implied goes with the note, and so does the inherited code the
    // note chose (`13457-7` for `LDL mg/dL (calc)`): both are read again from the corrected fields.
    // A received code and its method stay, and so does a code outside the tables.
    let received = match old {
        Some(row) => ownhealth_normalize::row_received(&mut *conn, row).await?,
        None => false,
    };
    // so does a method an alias or a name word gave, with the code that came with it (issue 397)
    let alias_chose = old.is_some_and(|row| row.basis().is_some_and(|b| b.method_derived && !b.keep_method));
    let method = old.filter(|_| !alias_chose).and_then(|row| {
        ownhealth_normalize::units::source_method(row.method.as_deref(), row.printed_unit.as_deref(), received)
    });
    let note_chose_code = old.is_some_and(|row| row.method.is_some()) && method.is_none() && !edited("loinc");
    let loinc =
        loinc.filter(|code| !(note_chose_code && ownhealth_normalize::tables::loinc_codes().contains_key(code.trim())));
    // the code lookups read it trimmed: an import may have stored the code with padding
    let loinc_code = loinc.map(str::trim);
    if let Some(key) = ["range", "flag", "note"].into_iter().find(|key| {
        fields
            .get(*key)
            .and_then(Value::as_str)
            .is_some_and(|v| v.trim().is_empty())
    }) {
        return Err(v2::bad_input_at(&format!("fields.{key}"), "is blank", None).into());
    }

    // the lab's printed range and flag: left out keeps the stored ones, null clears them
    let printed = |key: &str| {
        text(key)
            .map(|v| if edited(key) { v.trim() } else { v })
            .filter(|v| !v.is_empty())
    };
    let range = printed("range");
    let value_changed = old.is_none_or(|old| old.printed_value != value);
    // A printed flag belongs to the value it was printed beside: a new value or unit left out of
    // `flag` drops the old one, as hand entry and structured corrections do. A flag sent wins.
    let unit_changed = old.is_some_and(|old| old.printed_unit.as_deref() != unit);
    let flag = if !edited("flag") && old.is_some() && (value_changed || unit_changed) {
        None
    } else {
        printed("flag")
    };
    let printed_changed =
        old.is_some_and(|old| old.printed_ref_range.as_deref() != range || old.printed_flag.as_deref() != flag);

    let requested_code = fields.get("value_code").and_then(Value::as_str).map(str::trim);
    let old_code = old.and_then(|old| old.value_code.as_deref());
    let old_explicit = old_code.is_some_and(|code| !ordinal_code(code));
    if old_explicit && value_changed && requested_code.is_none_or(ordinal_code) {
        return Err(v2::bad_input().into());
    }

    let lang = ctx.principal.lang.as_str();
    let clear_code = fields.get("value_code").is_some_and(Value::is_null);
    // every new value is read the way hand entry reads it: a number, a qualitative result or a titre
    let kind = manual::parse_manual_value(value, None).ok();
    let parsed = (edited("value_code") || value_changed)
        .then(|| parse_value(value, lang, unit))
        .transpose()?;
    let ordinal = parsed.as_ref().and_then(|p| p.text_code.as_deref());
    if clear_code && (ordinal.is_some() || (!value_changed && old_code.is_some_and(ordinal_code))) {
        return Err(v2::bad_input().into());
    }
    let validate_code =
        edited("value_code") || old.is_some_and(|old| old.loinc.as_deref() != loinc || old.category != category);
    let explicit_code = if edited("value_code") { requested_code } else { old_code }.filter(|code| !ordinal_code(code));
    if requested_code.is_some_and(ordinal_code) && requested_code != ordinal {
        return Err(v2::bad_input().into());
    }
    if let Some(code) = explicit_code
        && validate_code
        && (!smoking_code_matches(value, code)
            || loinc_code != Some(SMOKING_LOINC)
            || category_scope(&category) != "read:vitals"
            || ordinal.is_some()
            || parsed.as_ref().is_some_and(|p| p.value.is_some()))
    {
        return Err(v2::bad_input().into());
    }
    let category = if explicit_code.is_some() && validate_code {
        "survey".into()
    } else {
        category
    };
    // An imported fact keeps its stored category, including after coded-result conversion.
    if old.is_some_and(|old| {
        !matches!(old.source_kind.as_str(), "self_reported" | "agent_written") && old.category != category
    }) {
        return Err(v2::bad_input().into());
    }
    // a qualitative result or a titre is no number: only a numeric value is checked as one
    let numeric_value = explicit_code.is_none()
        && ordinal.is_none()
        && !matches!(
            kind,
            Some(manual::ManualValueKind::Qualitative { .. } | manual::ManualValueKind::Titre { .. })
        )
        && (value_changed || (old_explicit && edited("value_code")));
    validate_observation_entry(
        value,
        &timing,
        Utc::now(),
        numeric_value,
        old.is_none() || edited("timing"),
    )?;
    // the normalizer must read the same number the hand-entry form reads ("1.234" is 1.234 typed by
    // hand but 1234 in a Spanish report), or the corrected value would be stored without one or with
    // another one
    if numeric_value {
        let stored = parse_value(value, lang, unit)?.value.map(|n| n.normalize());
        let typed = match manual::parse_manual_value(value, None) {
            Ok(manual::ManualValueKind::Numeric { value, .. }) => Some(value.normalize()),
            _ => None,
        };
        if stored.is_none() || stored != typed {
            return Err(v2::bad_input().into());
        }
    }
    let provider = report_provider(&mut *conn, old.and_then(|row| row.document_id)).await?;
    let inputs = RowIn {
        profile_id: ctx.permission.profile.id,
        printed_name: name,
        printed_value: value,
        printed_unit: unit,
        printed_range: range,
        printed_flag: flag,
        timing,
        lang,
        specimen: old.and_then(|row| row.specimen.as_deref()),
        provider: provider.as_deref(),
        loinc: loinc_code,
        method,
        document_id: old.and_then(|row| row.document_id),
    };
    let corrected_value = parsed.filter(|_| value_changed || requested_code.is_some_and(ordinal_code));
    let mut unassessed_checks = Vec::new();
    let mut obs = if let Some(old) = old {
        let keep_fields = !value_changed
            && !printed_changed
            && old.printed_name == name
            && old.printed_unit.as_deref() == unit
            && old.loinc.as_deref() == loinc
            && requested_code.is_none_or(|code| Some(code) == old_code);
        let value = if keep_fields { None } else { corrected_value };
        // the row is judged as if no pregnancy were recorded, as every stored row is (issue 517).
        // Its checks are what a reader who may not read the profile's reproductive facts (the
        // proposing agent, a reviewer) is shown: they never tell a date a pregnancy covers (issue 432)
        let normalized = normalize_correction_edited(conn, &inputs, old, value, edited("loinc")).await?;
        unassessed_checks = range_change_checks(&normalized.checks);
        let judged = normalized.observation;
        let identity = DerivedIdentity::from_observation(&judged);
        let mut observation = if keep_fields {
            let mut observation = old.correction_input(timing.at());
            // the range, bounds, flag and basis are the ones judged for the row as it is stored now
            // (a new date or sex can pick another band): the row rederive would store
            if observation.category == "laboratory" {
                observation.ref_low = judged.ref_low;
                observation.ref_high = judged.ref_high;
                observation.ref_applies = judged.ref_applies;
                observation.interpretation = judged.interpretation;
                observation.ref_basis = judged.ref_basis;
            }
            observation
        } else {
            judged
        };
        // A display unit may not encode the structured source's UCUM and canonical values.
        apply_derived_identity(&mut observation, &identity, loinc, false, Some(old));
        observation
    } else {
        normalize_row(conn, &inputs).await?.observation
    };
    // numeric bounds need a printed range: a range cleared with null takes its bounds and the
    // interpretation they gave with it
    if fields.get("range").is_some_and(Value::is_null) {
        obs.clear_reference_range();
    }
    obs.category = category;
    obs.source_kind = "agent_written".into();
    if let Some(loinc) = loinc {
        obs.loinc = Some(loinc.into());
    }
    if let Some(code) = explicit_code
        && validate_code
    {
        obs.value_code = Some(code.into());
        obs.value_num = None;
        obs.value_cmp = None;
        obs.value_text = Some(value.into());
        obs.value_canonical = None;
        obs.unit_canonical = None;
        obs.interpretation = None;
    }
    // a range with a band for pregnancy judges no result of a date a pregnancy covers, for any sex but
    // male; the sex is read with the pregnancy, so the stored checks depend on neither. A range kept
    // as evidence only judges nothing on any date
    let banded = old.is_some()
        && !obs.ref_basis.as_ref().is_some_and(|basis| basis.inactive)
        && ownhealth_normalize::pregnancy_band_could_judge(
            obs.printed_ref_range.as_deref(),
            obs.ref_basis.as_ref(),
            None,
        );
    let pregnancy_checks = if banded {
        range_change_checks(&[ownhealth_normalize::pregnancy_unjudged_check()])
    } else {
        unassessed_checks.clone()
    };
    let pregnant = ownhealth_normalize::pregnancy_covers(conn, ctx.permission, timing.calendar_date()).await?;
    Ok(ObservationInput {
        observation: obs,
        timing,
        pregnant,
        pregnancy_checks,
        unassessed_checks,
    })
}

fn proposal_source(ctx: &ReviewContext<'_>) -> SrcIn {
    SrcIn {
        actor_kind: "token".into(),
        actor_id: ctx.proposer.principal.user_id,
        profile_id: Some(ctx.proposer.permission.profile.id),
        import_ref: Some(format!("proposal#{}", ctx.proposal_id)),
        ..SrcIn::new("agent_proposal")
    }
}

/// Resolve label references before locking the proposal. The apply path rechecks the set
/// after locking the record it changes.
pub(in crate::tools) async fn label_documents_for_approval(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<BTreeSet<Uuid>> {
    let mut documents = BTreeSet::new();
    if draft.record_kind != "medication" {
        return Ok(documents);
    }
    if let Some(document) = label_document(conn, ctx, draft).await? {
        documents.insert(document);
    } else if draft
        .fields
        .as_ref()
        .and_then(|fields| fields.get("label_document_id"))
        .is_some_and(Value::is_null)
        && let Some(old) = target(conn, ctx, draft).await?
    {
        for (_, ids) in records::labels_of(conn, &[old.id()]).await? {
            for document in ids {
                if document_visible(conn, ctx.permission, document).await? {
                    documents.insert(document);
                }
            }
        }
    }
    Ok(documents)
}

async fn apply(conn: &mut PgConnection, ctx: &ReviewContext<'_>, proposal: &McpChange) -> ToolResult<AppliedChange> {
    let draft = &proposal.draft;
    let proposer = &ctx.proposer;
    let reviewer = ChangeContext {
        principal: proposer.principal,
        permission: ctx.reviewer_permission,
        runtime: proposer.runtime,
    };
    if let Some(old) = target(conn, proposer, draft).await? {
        let table = match old {
            Target::Observation(_) => {
                // the documents before the row, as the correction itself takes them; a retraction moves no note
                if draft.fields.is_some() {
                    ownhealth_core::review_locks::lock_correction_documents(conn, old.id()).await?;
                }
                "observation"
            }
            Target::Clinical { .. } => records::table_of(&draft.record_kind)?,
        };
        let sql = format!("select id from {table} where id = $1 for update");
        sqlx::query(AssertSqlSafe(sql))
            .bind(old.id())
            .execute(&mut *conn)
            .await?;
    }
    let auth = authorize(conn, proposer, draft).await?;
    check_version(proposer, draft, auth.old.as_ref())?;
    let reviewer_auth = authorize(conn, &reviewer, draft).await?;
    let sources = procedure_sources(draft, auth.old.as_ref());
    if !reviewer.permission.may_read_sensitive(CLINICAL_SCOPE)
        && change::sources_require_sensitive_review(conn, proposer.permission, &sources).await?
    {
        return Err(v2::scope_missing().into());
    }
    // the label resolves again here: it must still name the document the proposal named
    if let Some(label) = auth.label
        && (!ctx.submitted_documents.contains(&label)
            || !ctx.locked_documents.contains(&label)
            || label_document(conn, proposer, draft).await? != Some(label)
            || label_document(conn, &reviewer, draft).await? != reviewer_auth.label)
    {
        return Err(unknown().into());
    }
    let reason = draft.reason.as_deref().unwrap_or_default();
    let source = proposal_source(ctx);
    let committed = match (&draft.fields, auth.old.as_ref()) {
        (None, Some(old)) => {
            match old {
                Target::Clinical { id, .. } => retract_record(conn, &draft.record_kind, *id, reason).await?,
                Target::Observation(row) => retract_observation(conn, row.id, reason).await?,
            }
            return Ok(AppliedChange {
                ids: vec![old.id()],
                src_ids: vec![create_src(conn, &source).await?],
            });
        }
        (Some(fields), old) if draft.record_kind == "observation" => {
            let old = match old {
                Some(Target::Observation(row)) => Some(row.as_ref()),
                _ => None,
            };
            // judged again with every fact of the profile as it is now: the row stored on approval
            let ObservationInput {
                observation: obs,
                timing,
                ..
            } = observation_input(conn, proposer, draft, fields, old).await?;
            let reviewer_id = ctx.reviewer.user_id.ok_or_else(v2::scope_missing)?;
            let src = SrcRef::New(source.clone());
            let note = fields.get("note").and_then(Value::as_str);
            // Only the note the proposer saw is replaced, before the correction moves the others: any
            // other note, including one added while the proposal waited, follows the corrected reading.
            let replaced = match (old, proposal.replaces_note) {
                (Some(old), Some(ReplacedNote { note: Some(id) })) => {
                    // None: the note was edited or removed while the proposal waited, and the reviewer
                    // would overwrite a text nobody has seen
                    let labels = replace_value_note(conn, old, id, note.is_some(), reason)
                        .await?
                        .ok_or_else(v2::stale_version)?;
                    Some((id, labels))
                }
                // made before OwnHealth recorded which note a change replaces: the note the
                // proposer saw cannot be told from one added since, so nothing is overwritten
                (Some(_), None) if fields.contains_key("note") => return Err(note_unresolved().into()),
                _ => None,
            };
            let saved = if let Some(old) = old {
                correct_observation(conn, old, obs.clone(), &src, reason, reviewer_id, &timing).await?
            } else {
                commit_observation(
                    conn,
                    &obs,
                    &src,
                    CommitOptions {
                        reviewed_by: Some(reviewer_id),
                        ..CommitOptions::new("person")
                    }
                    .with_timing(&timing),
                )
                .await?
            };
            if let Some(note) = note {
                let mut labels = old.map_or_else(|| obs.sensitivity.clone(), |old| old.sensitivity.clone());
                let (supersedes, kept) = replaced.unzip();
                // the next version of a note keeps the labels of the one it replaces
                for label in kept.unwrap_or_default() {
                    if !labels.contains(&label) {
                        labels.push(label);
                    }
                }
                let note_src = create_src(conn, &source).await?;
                // and its title and links, so a visit it is linked to still shows it
                let note_id: Uuid = sqlx::query_scalar(
                    "insert into note (profile_id, kind, author_kind, author_id, lang, attach_to, body, effective_at, src_id, \
                     sensitivity, supersedes, title, visit_id, relative_ids, appointment_id) \
                     select $1, 'journal', 'agent', $2, $3, $4, $5, $6, $7, $8, $9, \
                     n.title, n.visit_id, coalesce(n.relative_ids, '{}'), n.appointment_id \
                     from (select 1) as one left join note n on n.id = $9 returning id",
                )
                .bind(obs.profile_id)
                .bind(proposer.principal.user_id)
                .bind(&proposer.principal.lang)
                .bind(&saved.src_id)
                .bind(note.trim())
                .bind(obs.effective_at)
                .bind(&note_src)
                .bind(&labels)
                .bind(supersedes)
                .fetch_one(&mut *conn)
                .await?;
                if let Some(before) = supersedes {
                    keep_note_evidence(conn, before, note_id).await?;
                }
            }
            saved
        }
        (Some(fields), old) => {
            // a proposal made before the card showed what a new name removes: the reviewer did not see it
            let cleared = cleared_identity(draft, old);
            if !cleared.is_empty() && proposal.next_fields.as_ref() != Some(&cleared) {
                return Err(identity_unshown().into());
            }
            let record = clinical_input(proposer, draft, fields, old)?;
            let src = clinical_source(conn, source, &record, old).await?;
            let saved = if let Some(old) = old {
                supersede_record_with_decision(conn, old.id(), &record, &src, "person", reason, false).await?
            } else {
                add_record(conn, &record, &src, RecordOptions::new("person")).await?
            };
            if let Some(label) = auth.label {
                records::add_label(conn, saved.id, label).await?;
            } else if fields.get("label_document_id").is_some_and(Value::is_null) {
                clear_visible_labels(conn, proposer.permission, saved.id, ctx.locked_documents).await?;
            }
            saved
        }
        _ => return Err(v2::bad_input().into()),
    };
    Ok(AppliedChange {
        ids: vec![committed.id],
        src_ids: vec![committed.src_id],
    })
}

async fn clear_visible_labels(
    conn: &mut PgConnection,
    perm: &Permission,
    medication: Uuid,
    locked_documents: &BTreeSet<Uuid>,
) -> ToolResult<()> {
    for (_, documents) in records::labels_of(conn, &[medication]).await? {
        for document in documents {
            if !document_visible(conn, perm, document).await? {
                continue;
            }
            if !locked_documents.contains(&document) {
                return Err(
                    ownhealth_core::Error::Lifecycle(ownhealth_core::review_locks::SOURCE_CHANGED.into()).into(),
                );
            }
            sqlx::query("delete from medication_label where medication_id = $1 and document_id = $2")
                .bind(medication)
                .bind(document)
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}

/// The saved codes and ingredient a correction removes with the old name ([`records::cleared_identity`]).
fn cleared_identity(draft: &ChangeDraft, old: Option<&Target>) -> Map<String, Value> {
    match (old, &draft.fields) {
        (Some(Target::Clinical { row, .. }), Some(fields)) => {
            records::cleared_identity(&draft.record_kind, Some(row), fields)
        }
        _ => Map::new(),
    }
}

fn identity_unshown() -> crate::envelope::ToolError {
    crate::envelope::ToolError::fix(
        v2::STALE_VERSION,
        "This proposal does not show the saved code or ingredient that the new name removes.",
        "Reject it and ask the agent to propose the change again.",
    )
}

fn note_unresolved() -> crate::envelope::ToolError {
    crate::envelope::ToolError::fix(
        v2::STALE_VERSION,
        "This proposal does not say which note it replaces.",
        "Reject it and ask the agent to propose the note change again.",
    )
}

async fn clinical_source(
    conn: &mut PgConnection,
    mut source: SrcIn,
    record: &RecordIn,
    old: Option<&Target>,
) -> ToolResult<SrcRef> {
    let Some(Target::Clinical { row, .. }) = old else {
        return Ok(SrcRef::New(source));
    };
    // Corrections retain the document boundary and an existing doctor attestation only while the
    // attested identity and confirmed status still match.
    let (document, attested): (Option<Uuid>, bool) =
        sqlx::query_as("select document_id, doctor_confirmed from src where id = $1")
            .bind(row["src_id"].as_str())
            .fetch_one(&mut *conn)
            .await?;
    source.document_id = document;
    let confirmed = match record {
        RecordIn::Condition(record) => record.verification_status == "confirmed",
        RecordIn::Allergy(record) => record.verification_status == "confirmed",
        _ => false,
    };
    if attested && confirmed && record.same_attested_identity(row) {
        // The stored flag is reserved for sources that carry a human attestation.
        source.kind = "manual".into();
        let id = create_src(conn, &source).await?;
        sqlx::query("update src set doctor_confirmed = true where id = $1")
            .bind(&id)
            .execute(conn)
            .await?;
        Ok(SrcRef::Id(id))
    } else {
        Ok(SrcRef::New(source))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    #[test]
    fn date_only_observations_allow_the_full_calendar_day_tomorrow() -> anyhow::Result<()> {
        let now = "2026-12-01T10:00:00Z".parse::<DateTime<Utc>>()?;
        let tomorrow = "2026-12-02T12:00:00Z".parse::<DateTime<FixedOffset>>()?;
        let day_after = "2026-12-03T12:00:00Z".parse::<DateTime<FixedOffset>>()?;
        for validate_value in [true, false] {
            assert!(
                validate_observation_entry(
                    "12",
                    &EffectiveTiming::new(tomorrow, EffectivePrecision::Date),
                    now,
                    validate_value,
                    true
                )
                .is_ok()
            );
            assert!(
                validate_observation_entry(
                    "12",
                    &EffectiveTiming::new(day_after, EffectivePrecision::Date),
                    now,
                    validate_value,
                    true
                )
                .is_err()
            );
            assert!(
                validate_observation_entry(
                    "12",
                    &EffectiveTiming::new(tomorrow, EffectivePrecision::Exact),
                    now,
                    validate_value,
                    true
                )
                .is_err()
            );
        }
        Ok(())
    }
}
