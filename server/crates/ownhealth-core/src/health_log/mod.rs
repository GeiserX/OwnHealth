//! Health log records: the record kinds a person logs over time (doses taken or skipped, and the
//! kinds that follow it), stored and versioned through one shared write path.
//!
//! Each kind is a [`KindSpec`]: its table, its typed fields, the records it may link, the labels it
//! always carries and its FHIR resource. Every kind's table has the shared record columns (`id`,
//! `profile_id`, `src_id`, `recorded_at`, `accepted_by`, `status`, `status_reason`, `supersedes`,
//! `superseded_at`, `sensitivity`) and the clinical lifecycle trigger, so the same code adds,
//! corrects, retracts, lists and exports every kind:
//!
//! - **One versioned write.** A correction locks the version it replaces (it must still be current
//!   and belong to the same profile), then writes a new version. A field the correction omits keeps
//!   its previous value; a field set to `null` is cleared. Labels carry forward unless the caller
//!   names new ones.
//! - **Links never lower visibility.** A link names one version of a record in the same profile. A
//!   newly set link must be visible to the writer. A record's labels always include the labels of
//!   every record it links, so a reader who cannot see the linked record cannot see this one either.
//! - **Child rows** (a questionnaire's answers, an order's items) are typed items of their parent
//!   version, so they share its lifecycle and labels.

pub mod kinds;
mod links;
pub use links::LinkField;

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use serde_json::{Map, Number, Value, json};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::lifecycle::{self, VersionView};
use crate::observations::{ACCEPTED_BY, Committed, SENSITIVITY};
use crate::provenance::{SrcRef, ensure_src};
use crate::pyjson;

pub use kinds::KINDS;

/// A record this kind may link: the table holding it and the kind name MCP uses for its handle
/// (`None` when MCP has no read view of that table, so the link is read and set in the app only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkTarget {
    pub table: &'static str,
    pub mcp_kind: Option<&'static str>,
    /// Copy this column of the linked record into this field when the field is empty
    /// (`("name", "medicine")`), so the record still says what it is after an export.
    pub copy: Option<(&'static str, &'static str)>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Ty {
    /// Trimmed text up to this many characters. Blank means absent.
    Text(usize),
    /// One of these values.
    Enum(&'static [&'static str]),
    /// `YYYY-MM-DD`.
    Date,
    /// An RFC 3339 date and time with an offset.
    DateTime,
    /// A decimal number at or above `min`.
    Number {
        min: Option<f64>,
    },
    /// A whole number in `min..=max`.
    Int {
        min: i64,
        max: i64,
    },
    Bool,
    /// Distinct trimmed texts.
    TextList {
        items: usize,
        len: usize,
    },
    /// A string, number or boolean (an answer of any type), text up to this many characters.
    Scalar(usize),
    /// A link to one version of another record in the same profile.
    Link(LinkTarget),
    /// Child items of this version, each with these fields, stored with the parent.
    Items {
        fields: &'static [Field],
        max: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Field {
    pub name: &'static str,
    pub ty: Ty,
    pub required: bool,
}

impl Field {
    pub const fn req(name: &'static str, ty: Ty) -> Self {
        Self {
            name,
            ty,
            required: true,
        }
    }

    pub const fn opt(name: &'static str, ty: Ty) -> Self {
        Self {
            name,
            ty,
            required: false,
        }
    }
}

pub struct KindSpec {
    /// The record kind (`dose_event`), also the MCP `record_kind` and the audit resource type.
    pub kind: &'static str,
    pub table: &'static str,
    /// Lock one row of `table` by id (`$1`) before a reviewed change rewrites it. A fixed statement
    /// per kind, so the review lock guard reads its whole text; `select id from <table> where id = $1 for update`.
    pub lock_row: &'static str,
    /// The REST collection under `/profiles/{p}/` (`dose-events`).
    pub path: &'static str,
    pub fields: &'static [Field],
    /// The text naming one record in a list (`medicine`).
    pub title_field: &'static str,
    /// The date fields that place a record in time, first present wins (`effective_at`).
    pub when_fields: &'static [&'static str],
    /// Labels every record of this kind carries, whatever the writer sends.
    pub forced_labels: &'static [&'static str],
    /// Rules across fields, on the complete normalized record.
    pub check: fn(&Map<String, Value>) -> Result<()>,
    /// The FHIR resource type this kind exports as and imports from.
    pub fhir_type: &'static str,
    /// For a resource type the importer already maps (Observation, Condition), or one that also
    /// holds other things (EpisodeOfCare): only a resource whose `category` or `type` has this code
    /// under [`RECORD_KIND_SYSTEM`] is this kind; `to_fhir` must write it.
    pub fhir_marker: Option<&'static str>,
    /// The FHIR resource for one stored version (row columns as JSON).
    pub to_fhir: fn(&Map<String, Value>) -> Value,
    /// The fields for a received FHIR resource, or why it cannot be read.
    pub from_fhir: fn(&Value) -> std::result::Result<Map<String, Value>, String>,
}

// Mapping functions do not participate in a kind's identity.
impl PartialEq for KindSpec {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
    }
}

impl std::fmt::Debug for KindSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KindSpec")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl KindSpec {
    pub fn field(&self, name: &str) -> Option<&'static Field> {
        self.fields.iter().find(|f| f.name == name)
    }

    pub fn links(&self) -> impl Iterator<Item = (&'static str, LinkTarget)> + '_ {
        self.link_fields().into_iter().map(|f| (f.name, f.target))
    }

    pub fn required(&self) -> Vec<&'static str> {
        self.fields.iter().filter(|f| f.required).map(|f| f.name).collect()
    }

    fn columns(&self) -> Vec<&'static str> {
        self.fields.iter().map(|f| f.name).collect()
    }

    fn when_sql(&self) -> String {
        let cols: Vec<String> = self
            .when_fields
            .iter()
            .map(|c| match self.field(c).map(|f| f.ty) {
                Some(Ty::Date) => format!("{c}::timestamptz"),
                _ => (*c).to_string(),
            })
            .chain(["recorded_at".to_string()])
            .collect();
        format!("coalesce({})", cols.join(", "))
    }
}

/// The FHIR category system naming an OwnHealth record kind on an exported resource.
pub const RECORD_KIND_SYSTEM: &str = "urn:ownhealth:fhir:record-kind";

/// The health log kind a received FHIR resource is: by its marker (in `category`, or in `type` for
/// a resource without a category, such as EpisodeOfCare) first, else by its type for kinds without
/// a marker.
pub fn kind_for_fhir(resource: &Value) -> Option<&'static KindSpec> {
    let rtype = resource["resourceType"].as_str()?;
    let marked = |code: &str| {
        ["category", "type"].iter().any(|key| {
            resource[*key].as_array().is_some_and(|cats| {
                cats.iter().any(|c| {
                    c["coding"].as_array().is_some_and(|cs| {
                        cs.iter()
                            .any(|x| x["system"] == RECORD_KIND_SYSTEM && x["code"] == code)
                    })
                })
            })
        })
    };
    KINDS.iter().copied().find(|k| {
        k.fhir_type == rtype
            && match k.fhir_marker {
                Some(code) => marked(code),
                None => true,
            }
    })
}

pub fn kind(name: &str) -> Option<&'static KindSpec> {
    KINDS.iter().copied().find(|k| k.kind == name)
}

pub fn kind_for_table(table: &str) -> Option<&'static KindSpec> {
    KINDS.iter().copied().find(|k| k.table == table)
}

pub fn tables() -> impl Iterator<Item = &'static str> {
    KINDS.iter().map(|k| k.table)
}

// ------------------------------------------------------------------ fields --

fn invalid(field: &str, why: impl std::fmt::Display) -> Error {
    Error::Invalid(format!("{field}: {why}"))
}

fn text_value(field: &str, value: &Value, max: usize) -> Result<Option<String>> {
    let Some(text) = value.as_str() else {
        return Err(invalid(field, "must be a string"));
    };
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if text.chars().count() > max {
        return Err(invalid(field, format!("must be at most {max} characters")));
    }
    Ok(Some(text.to_string()))
}

fn number_value(field: &str, value: &Value) -> Result<Number> {
    let text = match value {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.trim().to_string(),
        _ => return Err(invalid(field, "must be a number")),
    };
    let decimal = text
        .parse::<rust_decimal::Decimal>()
        .or_else(|_| rust_decimal::Decimal::from_scientific(&text))
        .map_err(|_| invalid(field, "must be a finite decimal number"))?;
    decimal
        .normalize()
        .to_string()
        .parse::<Number>()
        .map_err(|_| invalid(field, "must be a number"))
}

fn number_f64(number: &Number) -> f64 {
    number.to_string().parse().unwrap_or(f64::NAN)
}

/// One field's value, normalized. `Ok(None)` means absent (`null`, or blank text).
fn normalize_value(field: &Field, value: &Value) -> Result<Option<Value>> {
    let name = field.name;
    if value.is_null() {
        return Ok(None);
    }
    Ok(match field.ty {
        Ty::Text(max) => text_value(name, value, max)?.map(Value::String),
        Ty::Enum(allowed) => {
            let text = value.as_str().map(str::trim).unwrap_or_default();
            if !allowed.contains(&text) {
                return Err(invalid(
                    name,
                    format!("unknown value {value} (want one of {})", allowed.join(", ")),
                ));
            }
            Some(json!(text))
        }
        Ty::Date => {
            let text = value.as_str().map(str::trim).unwrap_or_default();
            if text.is_empty() && value.is_string() {
                return Ok(None);
            }
            let date = NaiveDate::parse_from_str(text, "%Y-%m-%d")
                .map_err(|_| invalid(name, "must be an ISO date (YYYY-MM-DD)"))?;
            Some(json!(date.to_string()))
        }
        Ty::DateTime => {
            let text = value.as_str().map(str::trim).unwrap_or_default();
            if text.is_empty() && value.is_string() {
                return Ok(None);
            }
            let at = pyjson::parse_datetime(text)
                .map_err(|_| invalid(name, "must be an RFC 3339 date and time with an offset"))?;
            Some(json!(at.to_rfc3339_opts(SecondsFormat::AutoSi, true)))
        }
        Ty::Number { min } => {
            if value.as_str().is_some_and(|s| s.trim().is_empty()) {
                return Ok(None);
            }
            let number = number_value(name, value)?;
            if let Some(min) = min
                && number_f64(&number) < min
            {
                return Err(invalid(name, format!("must be at least {min}")));
            }
            Some(Value::Number(number))
        }
        Ty::Int { min, max } => {
            let n = match value {
                Value::Number(n) => n.as_i64(),
                Value::String(s) if s.trim().is_empty() => return Ok(None),
                Value::String(s) => s.trim().parse().ok(),
                _ => None,
            }
            .ok_or_else(|| invalid(name, "must be a whole number"))?;
            if n < min || n > max {
                return Err(invalid(name, format!("must be between {min} and {max}")));
            }
            Some(json!(n))
        }
        Ty::Bool => Some(json!(
            value.as_bool().ok_or_else(|| invalid(name, "must be true or false"))?
        )),
        Ty::TextList { items, len } => {
            let Some(list) = value.as_array() else {
                return Err(invalid(name, "must be an array of strings"));
            };
            let mut out: Vec<String> = Vec::new();
            for item in list {
                if let Some(text) = text_value(name, item, len)?
                    && !out.contains(&text)
                {
                    out.push(text);
                }
            }
            if out.len() > items {
                return Err(invalid(name, format!("must have at most {items} entries")));
            }
            Some(json!(out))
        }
        Ty::Scalar(max) => match value {
            Value::String(_) => text_value(name, value, max)?.map(Value::String),
            Value::Number(_) => Some(Value::Number(number_value(name, value)?)),
            Value::Bool(_) => Some(value.clone()),
            _ => return Err(invalid(name, "must be a string, number or boolean")),
        },
        Ty::Link(_) => {
            let text = value.as_str().map(str::trim).unwrap_or_default();
            if text.is_empty() && value.is_string() {
                return Ok(None);
            }
            Some(json!(
                Uuid::parse_str(text)
                    .map_err(|_| invalid(name, "must be a record ID (UUID)"))?
                    .to_string()
            ))
        }
        Ty::Items { fields, max } => {
            let Some(list) = value.as_array() else {
                return Err(invalid(name, "must be an array of objects"));
            };
            if list.len() > max {
                return Err(invalid(name, format!("must have at most {max} entries")));
            }
            let mut out = Vec::with_capacity(list.len());
            for (i, item) in list.iter().enumerate() {
                let Some(item) = item.as_object() else {
                    return Err(invalid(name, "must be an array of objects"));
                };
                let prefix = format!("{name}[{i}]");
                out.push(Value::Object(normalize_fields(&prefix, fields, item, None)?));
            }
            Some(Value::Array(out))
        }
    })
}

fn normalize_fields(
    prefix: &str,
    fields: &[Field],
    raw: &Map<String, Value>,
    previous: Option<&Map<String, Value>>,
) -> Result<Map<String, Value>> {
    for key in raw.keys() {
        if !fields.iter().any(|f| f.name == key) {
            let names: Vec<_> = fields.iter().map(|f| f.name).collect();
            let at = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            return Err(invalid(
                &at,
                format!("unknown field (want one of {})", names.join(", ")),
            ));
        }
    }
    let mut out = Map::new();
    for field in fields {
        let at = if prefix.is_empty() {
            field.name.to_string()
        } else {
            format!("{prefix}.{}", field.name)
        };
        let value = match raw.get(field.name) {
            Some(value) => normalize_value(field, value).map_err(|e| match e {
                Error::Invalid(msg) if !prefix.is_empty() => Error::Invalid(format!("{prefix}.{msg}")),
                other => other,
            })?,
            // A correction keeps what it does not mention.
            None => previous
                .and_then(|p| p.get(field.name))
                .filter(|v| !v.is_null())
                .cloned(),
        };
        match value {
            Some(value) => {
                out.insert(field.name.into(), value);
            }
            None if field.required => return Err(invalid(&at, "required")),
            None => {
                out.insert(field.name.into(), Value::Null);
            }
        }
    }
    Ok(out)
}

/// The complete fields of a new version: `raw` checked against the kind, and on a correction the
/// fields `raw` omits taken from `previous`.
pub fn normalize(
    spec: &KindSpec,
    raw: &Map<String, Value>,
    previous: Option<&Map<String, Value>>,
) -> Result<Map<String, Value>> {
    let mut fields = normalize_fields("", spec.fields, raw, previous)?;
    // A changed link must not carry over the old target's name. Leave it empty for
    // insert to copy from the new target after checking visibility.
    if let Some(previous) = previous {
        for field in spec.fields {
            let name = field.name;
            if let Ty::Link(target) = field.ty
                && let Some((_, to)) = target.copy
                && !raw.contains_key(to)
                && let Some(id) = link_id(&fields, name)
                && Some(id) != link_id(previous, name)
            {
                fields.insert(to.into(), Value::Null);
            }
        }
    }
    (spec.check)(&fields)?;
    Ok(fields)
}

/// Check and deduplicate the labels a writer names.
pub fn clean_labels(labels: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(labels.len());
    for label in labels {
        if !SENSITIVITY.contains(&label.as_str()) {
            return Err(Error::Invalid(format!(
                "sensitivity: unknown value {label:?} (want one of {})",
                SENSITIVITY.join(", ")
            )));
        }
        if !out.contains(label) {
            out.push(label.clone());
        }
    }
    Ok(out)
}

pub fn row_labels(row: &Map<String, Value>) -> Vec<String> {
    row.get("sensitivity")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(ToOwned::to_owned).collect())
        .unwrap_or_default()
}

fn link_id(row: &Map<String, Value>, field: &str) -> Option<Uuid> {
    row.get(field)
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
}

// ------------------------------------------------------------------- write --

#[derive(Debug, Clone)]
pub struct WriteOptions {
    pub accepted_by: String,
    /// Whether the writer may see sensitive records: a newly set link must be visible to it.
    pub include_sensitive: bool,
    /// Original resource for deduplication. Manual entries leave this empty.
    pub fhir: Option<Value>,
}

impl WriteOptions {
    pub fn new(accepted_by: impl Into<String>, include_sensitive: bool) -> Self {
        Self {
            accepted_by: accepted_by.into(),
            include_sensitive,
            fhir: None,
        }
    }
}

/// The linked record, checked: same profile, a current or superseded version, and visible to the
/// writer unless the link was already on the version being corrected. Returns its labels and row.
async fn linked_row(
    conn: &mut PgConnection,
    field: &str,
    target: LinkTarget,
    profile_id: Uuid,
    id: Uuid,
    must_be_visible: bool,
    include_sensitive: bool,
) -> Result<Map<String, Value>> {
    let labels = links::successor_labels(target, "t", "pinned.id = t.id");
    let row: Option<Value> = sqlx::query_scalar(AssertSqlSafe(format!(
        "select to_jsonb(t.*) || jsonb_build_object('sensitivity', {labels}) from {} t
         where t.id = $1 and t.profile_id = $2
         and (t.status in ('current', 'superseded') or (not $3 and t.status = 'retracted'))
         and ($4 or cardinality({labels}) = 0)",
        target.table
    )))
    .bind(id)
    .bind(profile_id)
    .bind(must_be_visible)
    .bind(include_sensitive || !must_be_visible)
    .fetch_optional(conn)
    .await?;
    match row {
        Some(Value::Object(row)) => Ok(row),
        _ => Err(invalid(field, "unknown or unavailable record")),
    }
}

/// Check normalized links and fill their copied values before either queuing or committing.
/// A patch replaces an Items array as a whole. A retained id at the same path is still historical.
pub async fn resolve_links(
    conn: &mut PgConnection,
    spec: &KindSpec,
    profile_id: Uuid,
    fields: &mut Map<String, Value>,
    previous: Option<&Map<String, Value>>,
    include_sensitive: bool,
) -> Result<Vec<String>> {
    let mut labels = Vec::new();
    for link in spec.link_fields() {
        let kept: std::collections::HashSet<_> = previous.into_iter().flat_map(|p| link.ids(p)).collect();
        for item in link.containers_mut(fields) {
            let Some(id) = link_id(item, link.name) else { continue };
            let row = linked_row(
                conn,
                link.name,
                link.target,
                profile_id,
                id,
                !kept.contains(&id),
                include_sensitive,
            )
            .await?;
            labels.extend(row_labels(&row));
            if let Some((from, to)) = link.target.copy
                && item.get(to).is_none_or(Value::is_null)
                && let Some(text) = row.get(from)
            {
                let destination = link
                    .siblings
                    .iter()
                    .find(|f| f.name == to)
                    .ok_or_else(|| invalid(to, "unknown copy destination"))?;
                let value = normalize_value(destination, text)?.ok_or_else(|| invalid(to, "required"))?;
                item.insert(to.into(), value);
            }
        }
    }
    Ok(labels)
}

#[allow(clippy::too_many_arguments)]
async fn insert(
    conn: &mut PgConnection,
    spec: &KindSpec,
    profile_id: Uuid,
    mut fields: Map<String, Value>,
    labels: Vec<String>,
    previous: Option<&Map<String, Value>>,
    src: &SrcRef,
    opts: &WriteOptions,
) -> Result<Committed> {
    if !ACCEPTED_BY.contains(&opts.accepted_by.as_str()) {
        return Err(Error::Invalid(format!("unknown accepted_by {}", opts.accepted_by)));
    }
    let mut labels = clean_labels(&labels)?;
    for label in spec.forced_labels {
        if !labels.iter().any(|l| l == label) {
            labels.push((*label).to_string());
        }
    }
    labels.extend(resolve_links(conn, spec, profile_id, &mut fields, previous, opts.include_sensitive).await?);
    labels.sort();
    labels.dedup();
    let when = spec
        .when_fields
        .iter()
        .find_map(|f| fields.get(*f).and_then(Value::as_str).map(ToOwned::to_owned));
    let effective_at = when.and_then(|w| {
        pyjson::parse_datetime(&w)
            .ok()
            .map(|d| d.with_timezone(&Utc))
            .or_else(|| {
                NaiveDate::parse_from_str(&w, "%Y-%m-%d")
                    .ok()
                    .and_then(|d| d.and_hms_opt(0, 0, 0))
                    .map(|d| d.and_utc())
            })
    });
    let src_id = ensure_src(&mut *conn, src, Some(profile_id)).await?;
    let cols = spec.columns();
    let list = cols.join(", ");
    let from_record: Vec<String> = cols.iter().map(|c| format!("r.{c}")).collect();
    let sql = format!(
        "insert into {table} (profile_id, {list}, effective_at, src_id, accepted_by, status, supersedes, sensitivity, fhir, recorded_at) \
         select $1, {from}, $3, $4, $5, 'current', $6, $7, $8, \
         coalesce((select superseded_at from {table} where id = $6), now()) \
         from jsonb_populate_record(null::{table}, $2) r returning id",
        table = spec.table,
        from = from_record.join(", "),
    );
    let id: Uuid = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(Value::Object(fields))
        .bind(effective_at)
        .bind(&src_id)
        .bind(&opts.accepted_by)
        .bind(previous.and_then(|p| link_id(p, "id")))
        .bind(&labels)
        .bind(opts.fhir.as_ref())
        .fetch_one(conn)
        .await?;
    Ok(Committed { id, src_id })
}

/// Add a record. `labels` are the writer's own labels; linked records' labels are added to them.
pub async fn add(
    conn: &mut PgConnection,
    spec: &KindSpec,
    profile_id: Uuid,
    raw: &Map<String, Value>,
    labels: &[String],
    src: &SrcRef,
    opts: &WriteOptions,
) -> Result<Committed> {
    let fields = normalize(spec, raw, None)?;
    insert(conn, spec, profile_id, fields, labels.to_vec(), None, src, opts).await
}

/// Correct the current version `previous_id`: lock it, merge `patch` into it (omitted fields kept,
/// `null` clears), and write the new version. `labels: None` keeps the previous labels.
#[allow(clippy::too_many_arguments)]
pub async fn correct(
    conn: &mut PgConnection,
    spec: &KindSpec,
    profile_id: Uuid,
    previous_id: Uuid,
    patch: &Map<String, Value>,
    labels: Option<&[String]>,
    src: &SrcRef,
    opts: &WriteOptions,
    reason: &str,
) -> Result<Committed> {
    // Also protect callers using a bare connection. A rejected link or failed insert must
    // leave the predecessor current. Inside an existing transaction this is a savepoint.
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    // The profile comes before the record, as a deletion takes them: the new version refers to the profile,
    // and the other way round the two wait for each other until the server aborts one.
    if !crate::access::lock_profile_for_key_share(&mut tx, profile_id).await? {
        return Err(Error::NotFound(format!("No such {}.", spec.kind.replace('_', " "))));
    }
    let previous = lifecycle::lock_current(&mut tx, spec.table, previous_id).await?;
    if link_id(&previous, "profile_id") != Some(profile_id) {
        return Err(Error::Lifecycle(format!("{} belongs to another profile", spec.kind)));
    }
    let previous = stored_fields(spec, previous);
    let fields = normalize(spec, patch, Some(&previous))?;
    let labels = match labels {
        Some(labels) => labels.to_vec(),
        None => row_labels(&previous),
    };
    let reason = Some(reason.trim()).filter(|r| !r.is_empty()).unwrap_or("corrected");
    lifecycle::mark_superseded(&mut tx, spec.table, previous_id, Some(reason)).await?;
    let committed = insert(&mut tx, spec, profile_id, fields, labels, Some(&previous), src, opts).await?;
    tx.commit().await?;
    Ok(committed)
}

pub async fn retract(conn: &mut PgConnection, spec: &KindSpec, profile_id: Uuid, id: Uuid, reason: &str) -> Result<()> {
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    let row = lifecycle::lock_current(&mut tx, spec.table, id).await?;
    if link_id(&row, "profile_id") != Some(profile_id) {
        return Err(Error::Lifecycle(format!("{} belongs to another profile", spec.kind)));
    }
    lifecycle::retract(&mut tx, spec.table, id, reason).await?;
    tx.commit().await?;
    Ok(())
}

// -------------------------------------------------------------------- read --

/// Stored JSON in the shape the API returns: datetimes in UTC RFC 3339, numbers as numbers.
pub fn stored_fields(spec: &KindSpec, mut row: Map<String, Value>) -> Map<String, Value> {
    let instant = |v: &mut Value| {
        if let Some(text) = v.as_str()
            && let Ok(at) = pyjson::parse_datetime(text)
        {
            *v = json!(at.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::AutoSi, true));
        }
    };
    for (key, value) in row.iter_mut() {
        let is_time = matches!(key.as_str(), "recorded_at" | "superseded_at" | "effective_at")
            || spec.field(key).is_some_and(|f| f.ty == Ty::DateTime);
        if is_time {
            instant(value);
        }
    }
    row
}

fn objects(spec: &KindSpec, values: Vec<Value>) -> Vec<Map<String, Value>> {
    values
        .into_iter()
        .filter_map(|v| match v {
            Value::Object(m) => Some(stored_fields(spec, m)),
            _ => None,
        })
        .collect()
}

/// One version, if it is in this profile and the reader may see its labels.
pub async fn get(
    conn: &mut PgConnection,
    spec: &KindSpec,
    profile_id: Uuid,
    id: Uuid,
    include_sensitive: bool,
) -> Result<Option<Map<String, Value>>> {
    let sql = format!(
        "select {} from {} t where t.id = $1 and t.profile_id = $2 and ($3 or cardinality({}) = 0)",
        spec.row_sql("t"),
        spec.table,
        spec.sensitivity_sql("t")
    );
    let found: Vec<Value> = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(id)
        .bind(profile_id)
        .bind(include_sensitive)
        .fetch_all(conn)
        .await?;
    Ok(objects(spec, found).pop())
}

/// The versions a reader may see, newest first by when the record happened.
pub async fn list(
    conn: &mut PgConnection,
    spec: &KindSpec,
    profile_id: Uuid,
    as_of: Option<DateTime<Utc>>,
    include_sensitive: bool,
    view: VersionView,
) -> Result<Vec<Map<String, Value>>> {
    let predicate = view.predicate("$2");
    let sql = format!(
        "select {row} from {table} t \
         where profile_id = $1 and {predicate} and ($3 or cardinality({labels}) = 0) \
         order by {when} desc, id",
        table = spec.table,
        when = spec.when_sql(),
        row = spec.row_sql("t"),
        labels = spec.sensitivity_sql("t"),
    );
    let found: Vec<Value> = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(as_of)
        .bind(include_sensitive)
        .fetch_all(conn)
        .await?;
    let mut found = objects(spec, found);
    for row in &mut found {
        let left: Option<DateTime<Utc>> = row
            .get("superseded_at")
            .and_then(Value::as_str)
            .and_then(|s| pyjson::parse_datetime(s).ok())
            .map(|d| d.with_timezone(&Utc));
        if left.zip(as_of).is_some_and(|(at, cutoff)| at > cutoff) {
            row.insert("status".into(), json!("current"));
            row.insert("status_reason".into(), Value::Null);
            row.insert("superseded_at".into(), Value::Null);
        }
    }
    Ok(found)
}

/// Which of these linked ids the reader may see (same profile, labels allowed).
pub async fn visible_links(
    conn: &mut PgConnection,
    target: LinkTarget,
    profile_id: Uuid,
    ids: &[Uuid],
    include_sensitive: bool,
) -> Result<std::collections::HashSet<Uuid>> {
    if ids.is_empty() {
        return Ok(Default::default());
    }
    let found: Vec<Uuid> = sqlx::query_scalar(AssertSqlSafe(format!(
        "select id from {} t where profile_id = $1 and id = any($2) and ($3 or cardinality({}) = 0)",
        target.table,
        links::successor_labels(target, "t", "pinned.id = t.id")
    )))
    .bind(profile_id)
    .bind(ids)
    .bind(include_sensitive)
    .fetch_all(conn)
    .await?;
    Ok(found.into_iter().collect())
}

/// Visible approved versions, oldest first. A hidden anchor cannot reveal a related id.
pub async fn history(
    conn: &mut PgConnection,
    spec: &KindSpec,
    profile_id: Uuid,
    id: Uuid,
    include_sensitive: bool,
) -> Result<Vec<Map<String, Value>>> {
    let sql = format!(
        "with recursive anchor as (
            select t.id, t.supersedes, 0 as pos from {table} t where t.id = $1 and t.profile_id = $2
            and t.status <> 'provisional' and ($3 or cardinality({labels}) = 0)
        ), older as (
            select * from anchor union all
            select t.id, t.supersedes, o.pos - 1 from {table} t join older o on t.id = o.supersedes
            where t.profile_id = $2
        ), newer as (
            select * from anchor union all
            select t.id, t.supersedes, n.pos + 1 from {table} t join newer n on t.supersedes = n.id
            where t.profile_id = $2
        )
        select {row} from {table} t join (select * from older union all select * from newer where pos > 0) c on t.id = c.id
        where t.status <> 'provisional' and ($3 or cardinality({labels}) = 0) order by c.pos",
        table = spec.table, labels = spec.sensitivity_sql("t"), row = spec.row_sql("t")
    );
    let values = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(id)
        .bind(profile_id)
        .bind(include_sensitive)
        .fetch_all(conn)
        .await?;
    Ok(objects(spec, values))
}

/// The FHIR resource of a stored version: the kind's mapping plus the shared metadata (id, the
/// lifecycle tag, the local labels as security labels).
pub fn fhir_resource(spec: &KindSpec, row: &Map<String, Value>) -> Value {
    let mut resource = (spec.to_fhir)(row);
    resource["resourceType"] = json!(spec.fhir_type);
    if let Some(id) = row.get("id") {
        resource["id"] = id.clone();
    }
    let labels = row_labels(row);
    if !labels.is_empty() {
        resource["meta"]["security"] = json!(
            labels
                .iter()
                .map(|l| json!({"system": SECURITY_SYSTEM, "code": l}))
                .collect::<Vec<_>>()
        );
    }
    resource
}

/// The code system OwnHealth writes its local labels with, and reads back on import.
pub const SECURITY_SYSTEM: &str = "urn:ownhealth:sensitivity";

/// The local labels a received resource carries under [`SECURITY_SYSTEM`].
pub fn fhir_labels(resource: &Value) -> Vec<String> {
    resource["meta"]["security"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["system"] == SECURITY_SYSTEM)
        .filter_map(|s| s["code"].as_str())
        .filter(|c| SENSITIVITY.contains(c))
        .map(ToOwned::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_correction_keeps_omitted_fields_and_clears_nulls() {
        let spec = kinds::DOSE_EVENT;
        let first = normalize(
            spec,
            json!({"medicine": "Ibuprofen", "dose_state": "taken", "occurred_at": "2026-03-01T08:00:00+01:00",
                   "dose": 0.5, "unit": "tablet", "route": "oral"})
            .as_object()
            .expect("object"),
            None,
        )
        .expect("valid dose");
        let next = normalize(spec, json!({"route": null}).as_object().expect("object"), Some(&first))
            .expect("valid correction");
        assert_eq!(next["dose"], json!(0.5));
        assert_eq!(next["unit"], json!("tablet"));
        assert_eq!(next["route"], Value::Null);
    }

    #[test]
    fn errors_name_the_field_and_the_allowed_values() {
        let spec = kinds::DOSE_EVENT;
        let err = normalize(
            spec,
            json!({"medicine": "x", "dose_state": "maybe", "occurred_at": "2026-03-01T08:00:00Z"})
                .as_object()
                .expect("object"),
            None,
        )
        .expect_err("unknown dose state")
        .to_string();
        assert!(
            err.starts_with("dose_state:") && err.contains("taken, skipped, unknown"),
            "{err}"
        );
        let err = normalize(spec, json!({"colour": "red"}).as_object().expect("object"), None)
            .expect_err("unknown field")
            .to_string();
        assert!(err.starts_with("colour: unknown field"), "{err}");
    }
}
