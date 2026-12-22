//! Lane A: `api/observations.py`. Observations, one analyte's trend, and user-added aliases
//! (CONTRACTS.md section 5).
//!
//! Values come back as printed by default (`units=as_reported`); `si` and `conventional` convert
//! with the normalizer and fall back to the printed value when a unit does not convert. No status
//! words are computed here: those come from lane E.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Days, NaiveDate, NaiveTime, TimeZone, Utc};
use ownhealth_core::Error;
use ownhealth_core::Runtime;
use ownhealth_core::access::{Permission, Principal, PrincipalKind, lock_own_permission};
use ownhealth_core::audit::{AuditEvent, hash_arg, write_audit};
use ownhealth_core::issuer::{self, DocIssuer, document_issuers, groups_named, groups_shown, shown_groups, src_labels};
use ownhealth_core::lifecycle;
use ownhealth_core::observations::{CATEGORIES, Observation, ObservationQuery, category_scope, list_observations};
use ownhealth_core::pyjson::decimal_to_f64;
use ownhealth_core::records::list_records;
use ownhealth_normalize::{self as normalize, AliasIn, ResolveQuery, tables};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::error::{ApiError, ApiResult};
use crate::extract::Caller;
use ownhealth_normalize::text::py_repr;
use ownhealth_rules::engine::{MethodKey, method_key};

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/profiles/{p}/observations", get(observations))
        .route("/profiles/{p}/trend", get(trend))
        .route("/aliases", post(add_alias))
}

const UNITS: [&str; 3] = ["si", "conventional", "as_reported"];

fn bad_input(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "bad_input", message)
}

/// FastAPI's 422 for a query or body value that fails validation: `{"detail": [{type, loc, msg, input}]}`.
#[derive(Debug)]
pub struct Validation(Value);

impl axum::response::IntoResponse for Validation {
    fn into_response(self) -> axum::response::Response {
        (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"detail": [self.0]}))).into_response()
    }
}

pub enum Failure {
    Api(ApiError),
    Validation(Validation),
}

impl<E: Into<ApiError>> From<E> for Failure {
    fn from(e: E) -> Failure {
        Failure::Api(e.into())
    }
}

impl axum::response::IntoResponse for Failure {
    fn into_response(self) -> axum::response::Response {
        match self {
            Failure::Api(e) => e.into_response(),
            Failure::Validation(v) => v.into_response(),
        }
    }
}

type Answer = Result<Json<Value>, Failure>;

fn invalid(kind: &str, loc: &[&str], msg: &str, input: Value) -> Failure {
    Failure::Validation(Validation(
        json!({"type": kind, "loc": loc, "msg": msg, "input": input}),
    ))
}

/// The last value of a query parameter, as Starlette's `QueryParams.get`.
fn param<'a>(q: &'a [(String, String)], key: &str) -> Option<&'a str> {
    q.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// `lang` (`validate::lang`): a registry language, the first one when absent.
fn lang_param(q: &[(String, String)]) -> Result<&'static str, Failure> {
    crate::validate::lang(param(q, "lang"))
        .map(|l| l.unwrap_or(ownhealth_core::langs::LANGS[0]))
        .map_err(|e| Failure::Validation(Validation(e)))
}

fn units_param(q: &[(String, String)]) -> Result<&str, Failure> {
    match param(q, "units") {
        None => Ok("as_reported"),
        Some(u) if UNITS.contains(&u) => Ok(u),
        Some(u) => Err(invalid(
            "literal_error",
            &["query", "units"],
            "Input should be 'si', 'conventional' or 'as_reported'",
            json!(u),
        )),
    }
}

fn date_param(q: &[(String, String)], key: &str) -> Result<Option<NaiveDate>, Failure> {
    match param(q, key) {
        None => Ok(None),
        Some(s) => NaiveDate::parse_from_str(s, "%Y-%m-%d").map(Some).map_err(|_| {
            invalid(
                "date_from_datetime_parsing",
                &["query", key],
                "Input should be a valid date or datetime, invalid character in year",
                json!(s),
            )
        }),
    }
}

fn non_empty(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.is_empty())
}

/// A UCUM code as a person reads it: 10*3/uL -> 10³/µL, u[IU]/mL -> µIU/mL, {INR} -> ''.
pub fn pretty_unit(ucum: &str) -> String {
    let mut s = ucum.to_string();
    for (a, b) in [("10*12", "10¹²"), ("10*9", "10⁹"), ("10*6", "10⁶"), ("10*3", "10³")] {
        s = s.replace(a, b);
    }
    // re.sub(r"(?<![A-Za-z])u(?=g|L|mol|\[IU\]|kat|U)", "µ", s)
    let mut micro = String::with_capacity(s.len());
    let mut prev: Option<char> = None;
    for (i, c) in s.char_indices() {
        let rest = &s[i + c.len_utf8()..];
        let ahead = ["g", "L", "mol", "[IU]", "kat", "U"]
            .iter()
            .any(|p| rest.starts_with(p));
        if c == 'u' && !prev.is_some_and(|p| p.is_ascii_alphabetic()) && ahead {
            micro.push('µ');
        } else {
            micro.push(c);
        }
        prev = Some(c);
    }
    let s = micro
        .replace("[IU]", "IU")
        .replace("[arb'U]", "U")
        .replace("/{1.73_m2}", "/1.73 m²")
        .replace("mm[Hg]", "mmHg")
        .replace("/[HPF]", "/HPF")
        .replace("(24.h)", "24 h");
    // re.sub(r"\{[^}]*\}|\[pH\]", "", s)
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while !rest.is_empty() {
        if rest.starts_with("[pH]") {
            rest = &rest[4..];
            continue;
        }
        if rest.starts_with('{')
            && let Some(end) = rest.find('}')
        {
            rest = &rest[end + 1..];
            continue;
        }
        let c = rest.chars().next().unwrap_or_default();
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

fn group_unit(group: &str, key: &str) -> Option<String> {
    normalize::group_units(group)?
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

/// Display unit for `r`'s stored numeric value: show `carried_ucum` ONLY when an archive approval
/// explicitly re-expressed the row (`basis.reexpressed == true`) while keeping the paper's
/// `printed_unit` as evidence; everything else displays `printed_unit` as before.
fn displayed_unit(r: &Observation) -> Option<String> {
    r.basis()
        .filter(|b| b.reexpressed)
        .and_then(|b| b.carried_ucum.as_deref())
        .map(pretty_unit)
        .or_else(|| r.printed_unit.clone())
}

/// (value, unit as shown) for one observation in the requested units.
fn shown(r: &Observation, units: &str) -> ApiResult<(Option<f64>, Option<String>)> {
    let printed = displayed_unit(r);
    let Some(value) = r.value_num else {
        return Ok((None, printed));
    };
    if units == "as_reported" {
        return Ok((Some(decimal_to_f64(&value)), printed));
    }
    let target = non_empty(group_unit(&r.alias_group, units).as_deref()).map(String::from);
    if let (Some(target), Some(ucum)) = (target, non_empty(r.unit_ucum.as_deref())) {
        if target == ucum {
            return Ok((Some(decimal_to_f64(&value)), printed));
        }
        if let Some(conv) = normalize::convert(value, ucum, &target, &r.alias_group)? {
            return Ok((Some(decimal_to_f64(&conv)), Some(pretty_unit(&target))));
        }
    }
    Ok((Some(decimal_to_f64(&value)), printed))
}

/// Lane E's status word for this marker as of the point's day: the UI colours points with it and
/// never computes one itself.
/// The status of chart point `r` as of itself: the engine sees only readings in `categories`
/// (the categories the caller may read) up to and including `r`.
async fn status(
    conn: &mut PgConnection,
    profile_id: Uuid,
    r: &Observation,
    day: NaiveDate,
    categories: &[&str],
) -> ApiResult<Value> {
    let through = ownhealth_rules::engine::Cutoff {
        effective_at: r.effective_at,
        recorded_at: r.recorded_at,
        id: r.id,
    };
    Ok(json!(
        ownhealth_rules::status_word_through(conn, profile_id, &r.alias_group, day, through, Some(categories)).await?
    ))
}

/// What an answer shows of the issuers of the rows it returns ([`issuer`]): each row's source label
/// and lab. A label's issuer and a row's lab show only to a reader with the scope of the document they
/// come from, even on a row of another category that stays linked to it (a lab result corrected into
/// a vital sign). A shown issuer counts as a read of that scope, and through emergency access as a use
/// of it, so this is built once, from the rows the answer returns, never from rows it leaves out.
struct Shown {
    src: HashMap<String, Value>,
    labs: HashMap<Uuid, DocIssuer>,
    /// The lab a person named on a value typed by hand, by source: their own words, read with the
    /// value's own scope, never a document's issuer.
    typed_labs: HashMap<String, String>,
}

impl Shown {
    async fn of(conn: &mut PgConnection, perm: &Permission, rows: &[&Observation]) -> ApiResult<Self> {
        let src_ids: Vec<String> = rows
            .iter()
            .map(|r| r.src_id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let labs = document_issuers(&mut *conn, &docs_of(rows.iter().copied())).await?;
        let typed_labs = typed_labs(&mut *conn, rows.iter().copied()).await?;
        let src = src_labels(&mut *conn, perm, &src_ids)
            .await?
            .into_iter()
            .map(|(id, label)| (id, json!(label)))
            .collect();
        Ok(Shown { src, labs, typed_labs })
    }

    /// The source label of row `r`.
    fn src_label(&self, r: &Observation) -> Value {
        self.src.get(&r.src_id).cloned().unwrap_or(Value::Null)
    }

    /// The lab of row `r` as `perm` may see it.
    fn lab(&self, perm: &Permission, r: &Observation) -> Value {
        match r.document_id {
            Some(d) => self
                .labs
                .get(&d)
                .and_then(|i| i.shown(perm))
                .map_or(Value::Null, |l| json!(l)),
            None => self.typed_labs.get(&r.src_id).map_or(Value::Null, |l| json!(l)),
        }
    }
}

/// The lab a person named on each hand-typed value of `rows` (migration 1871), by source: a value
/// read from a report has its report's issuer instead, so only rows with no document are asked about.
async fn typed_labs<'a>(
    conn: &mut PgConnection,
    rows: impl IntoIterator<Item = &'a Observation>,
) -> ApiResult<HashMap<String, String>> {
    let ids: Vec<String> = rows
        .into_iter()
        .filter(|r| r.document_id.is_none())
        .map(|r| r.src_id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let found: Vec<(String, String)> =
        sqlx::query_as("select id, lab from src where id = any($1) and kind = 'manual' and lab is not null")
            .bind(&ids)
            .fetch_all(&mut *conn)
            .await?;
    Ok(found.into_iter().collect())
}

/// The raw lab of row `r` for comparisons: its report's issuer, or the lab a person typed with it.
/// It never leaves the server; what a point shows is [`Shown::lab`].
fn raw_lab<'a>(
    r: &Observation,
    issuers: &'a HashMap<Uuid, DocIssuer>,
    typed: &'a HashMap<String, String>,
) -> Option<&'a str> {
    match r.document_id {
        Some(d) => issuers.get(&d).and_then(DocIssuer::raw),
        None => typed.get(&r.src_id).map(String::as_str),
    }
}

/// The documents rows were read from, once each.
/// The ids of the sources of `rows` that are FHIR imports.
/// The sources of `rows` a FHIR import wrote, each with the `import_ref` naming the part of the
/// resource its row's value came from.
async fn fhir_import_srcs(
    conn: &mut PgConnection,
    rows: &[Observation],
) -> ApiResult<BTreeMap<String, Option<String>>> {
    let ids: Vec<String> = rows
        .iter()
        .map(|r| r.src_id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let found: Vec<(String, Option<String>)> =
        sqlx::query_as("select id, import_ref from src where kind = 'fhir_import' and id = any($1)")
            .bind(&ids)
            .fetch_all(&mut *conn)
            .await?;
    Ok(found.into_iter().collect())
}

fn docs_of<'a>(rows: impl IntoIterator<Item = &'a Observation>) -> Vec<Uuid> {
    rows.into_iter()
        .filter_map(|r| r.document_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn allowed(perm: &Permission, category: Option<&str>) -> Result<Vec<&'static str>, Failure> {
    if let Some(category) = non_empty(category) {
        // one category-to-scope table for every reader and writer: ownhealth_core::observations
        let Some(cat) = CATEGORIES.into_iter().find(|c| *c == category) else {
            return Err(bad_input(format!("Unknown category {}.", py_repr(category))).into());
        };
        let scope = category_scope(cat);
        if !perm.has(scope) {
            return Err(Error::access_denied("insufficient_scope", format!("This needs {scope}.")).into());
        }
        return Ok(vec![cat]);
    }
    let cats: Vec<&str> = CATEGORIES.into_iter().filter(|c| perm.has(category_scope(c))).collect();
    if cats.is_empty() {
        return Err(Error::access_denied(
            "insufficient_scope",
            "This needs read:labs, read:vitals or read:wearables.",
        )
        .into());
    }
    Ok(cats)
}

/// Whether `perm` reads a row of `category` among categories `cats`, sensitive or not.
fn readable(perm: &Permission, cats: &[&str], category: &str, sensitive: bool) -> bool {
    cats.contains(&category) && (!sensitive || perm.may_read_sensitive(category_scope(category)))
}

fn reads_sensitive(perm: &Permission, cats: &[&str]) -> bool {
    cats.iter().any(|c| perm.may_read_sensitive(category_scope(c)))
}

fn via(p: &Principal) -> &'static str {
    if p.kind == PrincipalKind::Token { "api" } else { "ui" }
}

async fn audit(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &Permission,
    action: &str,
    rows: &[Observation],
    args: Option<&str>,
) -> ApiResult<()> {
    let src_ids: Vec<String> = rows
        .iter()
        .map(|r| r.src_id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut ev = AuditEvent::new(principal.actor_kind(), via(principal), action);
    ev.actor_id = principal.user_id;
    ev.token_id = principal.token_id;
    ev.profile_id = Some(perm.profile.id);
    ev.resource_type = Some("observation".into());
    ev.src_ids = (!src_ids.is_empty()).then_some(src_ids);
    ev.args_summary = non_empty(args).map(hash_arg);
    ev.rows_out = Some(i32::try_from(rows.len()).unwrap_or(i32::MAX));
    write_audit(conn, &ev).await?;
    Ok(())
}

async fn query_groups(
    conn: &mut PgConnection,
    q: &str,
    household_id: Uuid,
    profile_id: Uuid,
    lang: &str,
) -> ApiResult<BTreeSet<String>> {
    let res = normalize::resolve_analyte(
        Some(conn),
        q,
        &ResolveQuery {
            lang,
            household_id: Some(household_id),
            profile_id: Some(profile_id),
            lookup: true,
            ..Default::default()
        },
    )
    .await?;
    let mut groups: BTreeSet<String> = res.candidates.iter().map(|c| c.alias_group.clone()).collect();
    if res.reasons.is_empty() {
        groups.insert(res.alias_group);
    }
    Ok(groups)
}

fn day_of(r: &Observation) -> NaiveDate {
    r.effective_at.date_naive()
}

async fn observations(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Query(q): Query<Vec<(String, String)>>,
) -> Answer {
    let units = units_param(&q)?;
    let from = date_param(&q, "from")?;
    let to = date_param(&q, "to")?;
    let text_q = non_empty(param(&q, "q"));
    let lang = lang_param(&q)?;
    let category = param(&q, "category");
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, None, None).await?;
    let cats = allowed(&perm, category)?;
    for category in &cats {
        perm.record_read(&[category_scope(category)]);
    }
    let loinc = non_empty(param(&q, "loinc").map(|l| l.strip_prefix("LOINC:").unwrap_or(l)));
    let asked_group = non_empty(param(&q, "alias_group"));
    // a group that names a lab, or hides one (`name@provider`), stands for the groups behind it the
    // reader may see: a lab they may not see matches nothing
    let behind = match asked_group {
        Some(g) => {
            groups_named(&mut tx, &perm, perm.profile.id, g, None, |c, s| {
                readable(&perm, &cats, c, s)
            })
            .await?
        }
        None => None,
    };
    let query = ObservationQuery {
        alias_group: if behind.is_some() {
            None
        } else {
            asked_group.map(String::from)
        },
        loinc: loinc.map(|l| vec![l.to_string()]).unwrap_or_default(),
        category: non_empty(category).map(String::from),
        since: from.map(|d| Utc.from_utc_datetime(&d.and_time(NaiveTime::MIN))),
        until: to
            .and_then(|d| d.and_hms_micro_opt(23, 59, 59, 999_999))
            .map(|t| Utc.from_utc_datetime(&t)),
        exclude_sensitive: !reads_sensitive(&perm, &cats),
        ..Default::default()
    };
    let mut rows: Vec<Observation> = list_observations(&mut tx, perm.profile.id, &query)
        .await?
        .into_iter()
        .filter(|r| readable(&perm, &cats, &r.category, !r.sensitivity.is_empty()))
        .filter(|r| behind.as_ref().is_none_or(|b| b.contains(&r.alias_group)))
        .collect();
    // a row a band for pregnancy could judge is shown unassessed to a reader without read:sensitive
    // (issue 432)
    normalize::withhold_pregnancy_assessments(&mut rows, &perm);
    if let Some(text_q) = text_q {
        let groups = query_groups(&mut tx, text_q, perm.profile.household_id, perm.profile.id, lang).await?;
        let fq = tables::fold(text_q);
        rows.retain(|r| groups.contains(&r.alias_group) || tables::fold(&r.printed_name).contains(&fq));
    }
    let returned: Vec<&Observation> = rows.iter().collect();
    let issuers = Shown::of(&mut tx, &perm, &returned).await?;
    // a row shows its group as a reply that names the group does, so the name it shows opens it again
    let groups = shown_groups(
        &mut tx,
        &perm,
        perm.profile.id,
        rows.iter().map(|r| r.alias_group.as_str()),
    )
    .await?;
    let mut items = Vec::with_capacity(rows.len());
    for r in &rows {
        let (value, unit) = shown(r, units)?;
        let name = non_empty(normalize::display_name(&r.alias_group, lang).as_deref())
            .map_or_else(|| r.printed_name.clone(), String::from);
        let mut item = json!({
            "id": r.id,
            "src": r.src_id,
            "src_label": issuers.src_label(r),
            "name": name,
            "printed": {
                "name": r.printed_name,
                "value": r.printed_value,
                "unit": r.printed_unit,
                "range": r.printed_ref_range,
                "flag": r.printed_flag,
            },
            "value": value,
            "unit": unit,
            "loinc": r.loinc,
            "alias_group": groups.group_shown(&r.alias_group),
            "interpretation": r.interpretation,
            "method": r.method,
            "date": day_of(r).format("%Y-%m-%d").to_string(),
            "lab": issuers.lab(&perm, r),
            "accepted_by": r.accepted_by,
            "status": r.status,
        });
        if let Some(cmp) = &r.value_cmp {
            item["comparator"] = json!(cmp);
        }
        let assumed = r.assumptions();
        if !assumed.is_empty() {
            item["assumptions"] = json!(assumed);
        }
        items.push(item);
    }
    let action = if text_q.is_some() { "search" } else { "read" };
    audit(&mut tx, &caller.0, &perm, action, &rows, text_q).await?;
    tx.commit().await?;
    Ok(Json(json!({ "items": items })))
}

/// The alias group a trend code names. A group only the profile's own results know is found through
/// a row the reader may read (`visible(category, sensitive)`), so a code answers alike whether or not
/// results the reader may not see hold it.
async fn group_for_code(
    conn: &mut PgConnection,
    profile_id: Uuid,
    code: &str,
    household_id: Uuid,
    lang: &str,
    visible: impl Fn(&str, bool) -> bool,
) -> ApiResult<Option<String>> {
    let c = code.strip_prefix("LOINC:").unwrap_or(code);
    if let Some(lc) = tables::loinc_codes().get(c) {
        return Ok(Some(lc.alias_group.clone()));
    }
    if tables::groups().contains_key(code) {
        return Ok(Some(code.to_string()));
    }
    let seen: Vec<(String, String, bool)> = sqlx::query_as(AssertSqlSafe(format!(
        "select alias_group, category, sensitivity <> '{{}}' from observation \
         where profile_id = $1 and (loinc = $2 or alias_group = $3) and {} order by alias_group",
        lifecycle::visible_sql("", "null")
    )))
    .bind(profile_id)
    .bind(c)
    .bind(code)
    .fetch_all(&mut *conn)
    .await?;
    if let Some((seen, _, _)) = seen
        .into_iter()
        .find(|(g, category, sensitive)| !g.is_empty() && visible(category, *sensitive))
    {
        return Ok(Some(seen));
    }
    let res = normalize::resolve_analyte(
        Some(conn),
        code,
        &ResolveQuery {
            lang,
            household_id: Some(household_id),
            profile_id: Some(profile_id),
            lookup: true,
            ..Default::default()
        },
    )
    .await?;
    Ok(if res.reasons.iter().any(|r| r == "unmapped") {
        None
    } else {
        Some(res.alias_group)
    })
}

fn window_start(window: &str, today: NaiveDate) -> ApiResult<Option<NaiveDate>> {
    if window == "all" {
        return Ok(None);
    }
    let w = window.strip_suffix('\n').unwrap_or(window); // Python's `$` also matches before a final newline
    let bad = || bad_input("window is P<n>D, P<n>M, P<n>Y or all.");
    let body = w.strip_prefix('P').ok_or_else(bad)?;
    let cut = body.char_indices().last().map_or(0, |(i, _)| i); // a char boundary, never mid-UTF-8
    let (digits, unit) = body.split_at(cut);
    let per = match unit {
        "D" => 1u64,
        "M" => 30,
        "Y" => 365,
        _ => return Err(bad()),
    };
    if digits.is_empty() || digits.len() > 7 || !digits.chars().all(|c| c.is_ascii_digit()) {
        return Err(bad());
    }
    let n: u64 = digits.parse().map_err(|_| bad())?;
    let start = today.checked_sub_days(Days::new(n * per));
    let year_one = NaiveDate::from_ymd_opt(1, 1, 1).unwrap_or(NaiveDate::MIN);
    match start.filter(|d| *d >= year_one) {
        Some(d) => Ok(Some(d)),
        None => Err(bad_input("window reaches before year 1.")), // the calendar has no such day
    }
}

/// Python's `repr(float)` for the numbers we print: shortest round trip, a ".0" on whole numbers.
fn py_float(x: f64) -> String {
    let s = x.to_string();
    if x.is_finite() && !s.contains(['.', 'e', 'E']) {
        format!("{s}.0")
    } else {
        s
    }
}

/// The limitation lines of a trend in one language; `{name}` fields are filled in.
struct Limits {
    /// The points of one code among several codes or methods: one point, and `{n}`. `{what}` is the
    /// LOINC long name, or with `own_name` the analyte's name in this language and its method; `{code}`
    /// is `LOINC:<code>`, `{bare}` the code alone.
    point: [&'static str; 2],
    own_name: bool,
    /// A method's words after the name (`, calculado`); any other method is printed as stored.
    methods: &'static [(&'static str, &'static str)],
    ranges: &'static str,
    switched: &'static str,
    /// `{from}` and `{to}` are units, `{how}` is [`Limits::molar`] or nothing.
    converted: &'static str,
    /// `{species}` (as a formula with `formula`) and `{g}`, the molar mass in this language's numbers.
    molar: &'static str,
    formula: bool,
    /// One value and `{n}` values in a unit that does not convert to `{t}`.
    skipped: [&'static str; 2],
}

/// The trend's limitation lines of every registry language, read with `langs::pick`.
const LIMITS: &[(&str, &Limits)] = &[
    (
        "es",
        &Limits {
            point: [
                "1 punto es {what} (LOINC {bare}).",
                "{n} puntos son {what} (LOINC {bare}).",
            ],
            own_name: true,
            methods: &[
                ("calculated", ", calculado"),
                ("direct", ", medida directa"),
                ("fasting", ", en ayunas"),
            ],
            ranges: "Los laboratorios usan rangos de referencia distintos.",
            switched: "Los dos últimos resultados son de otro método o laboratorio, así que el cambio no se compara con el valor de referencia del cambio.",
            converted: "Los valores impresos en {from} se muestran convertidos a {to}{how}.",
            molar: " con la masa molar de {species} ({g} g/mol)",
            formula: true,
            skipped: [
                "1 valor en una unidad que no se convierte a {t} no se dibuja.",
                "{n} valores en una unidad que no se convierte a {t} no se dibujan.",
            ],
        },
    ),
    (
        "en",
        &Limits {
            point: ["1 point is {what} ({code}).", "{n} points are {what} ({code})."],
            own_name: false,
            methods: &[],
            ranges: "Labs use different reference ranges.",
            switched: "The last two results come from a different method or lab, so the change is not compared with the reference change value.",
            converted: "Values printed in {from} are shown converted to {to}{how}.",
            molar: " with the molar mass of {species} ({g} g/mol)",
            formula: false,
            skipped: [
                "1 value in a unit that does not convert to {t} is not drawn.",
                "{n} values in a unit that does not convert to {t} are not drawn.",
            ],
        },
    ),
    (
        "de",
        &Limits {
            point: [
                "1 Punkt ist {what} (LOINC {bare}).",
                "{n} Punkte sind {what} (LOINC {bare}).",
            ],
            own_name: true,
            methods: &[
                ("calculated", ", berechnet"),
                ("direct", ", direkt gemessen"),
                ("fasting", ", nüchtern"),
            ],
            ranges: "Die Labore verwenden unterschiedliche Referenzbereiche.",
            switched: "Die letzten beiden Ergebnisse stammen von einer anderen Methode oder einem anderen Labor, daher wird die Änderung nicht mit dem Referenzwert der Änderung verglichen.",
            converted: "Werte, die in {from} gedruckt sind, werden in {to} umgerechnet angezeigt{how}.",
            molar: ", mit der molaren Masse von {species} ({g} g/mol)",
            formula: true,
            skipped: [
                "1 Wert in einer Einheit, die sich nicht in {t} umrechnen lässt, wird nicht gezeichnet.",
                "{n} Werte in einer Einheit, die sich nicht in {t} umrechnen lässt, werden nicht gezeichnet.",
            ],
        },
    ),
    (
        "fr",
        &Limits {
            point: [
                "1 point correspond à {what} (LOINC {bare}).",
                "{n} points correspondent à {what} (LOINC {bare}).",
            ],
            own_name: true,
            methods: &[
                ("calculated", ", calculé"),
                ("direct", ", mesure directe"),
                ("fasting", ", à jeun"),
            ],
            ranges: "Les laboratoires utilisent des intervalles de référence différents.",
            switched: "Les deux derniers résultats viennent d'une autre méthode ou d'un autre laboratoire, donc la variation n'est pas comparée à la valeur de référence de la variation.",
            converted: "Les valeurs imprimées en {from} sont affichées converties en {to}{how}.",
            molar: " avec la masse molaire de {species} ({g} g/mol)",
            formula: true,
            skipped: [
                "1 valeur dans une unité non convertible en {t} n'est pas tracée.",
                "{n} valeurs dans une unité non convertible en {t} ne sont pas tracées.",
            ],
        },
    ),
    (
        "ca",
        &Limits {
            point: [
                "1 punt és {what} (LOINC {bare}).",
                "{n} punts són {what} (LOINC {bare}).",
            ],
            own_name: true,
            methods: &[
                ("calculated", ", calculat"),
                ("direct", ", mesura directa"),
                ("fasting", ", en dejú"),
            ],
            ranges: "Els laboratoris fan servir intervals de referència diferents.",
            switched: "Els dos últims resultats són d'un altre mètode o laboratori, així que el canvi no es compara amb el valor de referència del canvi.",
            converted: "Els valors impresos en {from} es mostren convertits a {to}{how}.",
            molar: " amb la massa molar de {species} ({g} g/mol)",
            formula: true,
            skipped: [
                "1 valor en una unitat que no es converteix a {t} no es dibuixa.",
                "{n} valors en una unitat que no es converteix a {t} no es dibuixen.",
            ],
        },
    ),
    (
        "it",
        &Limits {
            point: [
                "1 punto è {what} (LOINC {bare}).",
                "{n} punti sono {what} (LOINC {bare}).",
            ],
            own_name: true,
            methods: &[
                ("calculated", ", calcolato"),
                ("direct", ", misura diretta"),
                ("fasting", ", a digiuno"),
            ],
            ranges: "I laboratori usano intervalli di riferimento diversi.",
            switched: "Gli ultimi due risultati provengono da un altro metodo o laboratorio, quindi la variazione non viene confrontata con il valore di riferimento della variazione.",
            converted: "I valori stampati in {from} sono mostrati convertiti in {to}{how}.",
            molar: " con la massa molare di {species} ({g} g/mol)",
            formula: true,
            skipped: [
                "1 valore in un'unità non convertibile in {t} non viene tracciato.",
                "{n} valori in un'unità non convertibile in {t} non vengono tracciati.",
            ],
        },
    ),
    (
        "pt",
        &Limits {
            point: [
                "1 ponto é {what} (LOINC {bare}).",
                "{n} pontos são {what} (LOINC {bare}).",
            ],
            own_name: true,
            methods: &[
                ("calculated", ", calculado"),
                ("direct", ", medição direta"),
                ("fasting", ", em jejum"),
            ],
            ranges: "Os laboratórios usam intervalos de referência diferentes.",
            switched: "Os dois últimos resultados são de outro método ou laboratório, por isso a mudança não é comparada com o valor de referência da mudança.",
            converted: "Os valores impressos em {from} são mostrados convertidos para {to}{how}.",
            molar: " com a massa molar de {species} ({g} g/mol)",
            formula: true,
            skipped: [
                "1 valor numa unidade que não se converte para {t} não é desenhado.",
                "{n} valores numa unidade que não se converte para {t} não são desenhados.",
            ],
        },
    ),
];

/// The registry languages the trend's limitation lines lack (`tests/langs.rs`).
pub fn missing_langs(langs: &[&str]) -> Vec<String> {
    ownhealth_core::langs::missing(&ownhealth_core::langs::codes(LIMITS), langs)
        .into_iter()
        .map(|l| format!("trend limitation lines have no `{l}` table"))
        .collect()
}

/// The chemical formula of a molar-table species ('cholesterol C27H46O' -> 'C27H46O'), which reads
/// the same in every language; the whole species when it has none.
fn formula(species: &str) -> &str {
    match species.rsplit_once(' ') {
        Some((_, f)) if f.starts_with(|c: char| c.is_ascii_uppercase()) && f.chars().any(|c| c.is_ascii_digit()) => f,
        _ => species,
    }
}

/// What a numeric row's unit is, to tell which rows may share an axis: its UCUM unit, or with none
/// the unit as printed, so two printed units the normalizer could not read never count as one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum UnitId {
    Ucum(String),
    Printed(Option<String>),
}

impl UnitId {
    fn of(r: &Observation) -> Self {
        match non_empty(r.unit_ucum.as_deref()) {
            Some(u) => UnitId::Ucum(u.to_string()),
            None => UnitId::Printed(non_empty(r.printed_unit.as_deref().map(str::trim)).map(String::from)),
        }
    }

    /// The UCUM unit values in it convert from, if it is one.
    fn ucum(&self) -> Option<String> {
        match self {
            UnitId::Ucum(u) => Some(u.clone()),
            UnitId::Printed(_) => None,
        }
    }
}

/// The unit most of the numeric rows `rows` were printed in; on a tie the one seen first (the oldest,
/// as get_trend breaks it).
fn most_common_unit(rows: &[Observation]) -> Option<UnitId> {
    // each unit's count and the place it was first seen, counted in one pass
    let mut counts: HashMap<UnitId, (usize, usize)> = HashMap::new();
    for (i, u) in rows
        .iter()
        .filter(|r| r.value_num.is_some())
        .map(UnitId::of)
        .enumerate()
    {
        counts.entry(u).or_insert((0, i)).0 += 1;
    }
    counts
        .into_iter()
        .max_by(|(_, (an, af)), (_, (bn, bf))| an.cmp(bn).then(bf.cmp(af)))
        .map(|(u, _)| u)
}

/// Python's `round(x, 1)` for a float.
fn round1(x: f64) -> f64 {
    format!("{x:.1}").parse().unwrap_or(x)
}

async fn trend(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Query(q): Query<Vec<(String, String)>>,
) -> Answer {
    let Some(code) = param(&q, "code") else {
        return Err(invalid("missing", &["query", "code"], "Field required", Value::Null));
    };
    let window = param(&q, "window").unwrap_or("P3Y");
    let units = units_param(&q)?;
    let lang = lang_param(&q)?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, None, None).await?;
    let cats = allowed(&perm, None)?;
    for category in &cats {
        perm.record_read(&[category_scope(category)]);
    }
    let profile_id = perm.profile.id;
    let visible = |c: &str, s: bool| readable(&perm, &cats, c, s);
    // a group shown with its lab hidden (`name@provider`) draws every group behind it as one series;
    // a group that names a lab the reader may not see is not found, as a lab that does not exist
    let behind = groups_named(&mut tx, &perm, profile_id, code, None, visible).await?;
    let found = match &behind {
        Some(b) => b.first().cloned(),
        None => group_for_code(&mut tx, profile_id, code, perm.profile.household_id, lang, visible).await?,
    };
    let Some(group) = found else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "unknown",
            format!("No analyte matches {}.", py_repr(code)),
        )
        .into());
    };
    let today = chrono::Local::now().date_naive();
    let start = window_start(window, today)?;
    let since = start.map(|d| Utc.from_utc_datetime(&d.and_time(NaiveTime::MIN)));
    let query = ObservationQuery {
        alias_group: if behind.is_some() { None } else { Some(group.clone()) },
        exclude_sensitive: !reads_sensitive(&perm, &cats),
        ..Default::default()
    };
    let mut rows: Vec<Observation> = list_observations(&mut tx, profile_id, &query)
        .await?
        .into_iter()
        .filter(|r| behind.as_ref().is_none_or(|b| b.contains(&r.alias_group)))
        .filter(|r| cats.contains(&r.category.as_str()))
        .filter(|r| r.sensitivity.is_empty() || perm.may_read_sensitive(category_scope(&r.category)))
        // a value dated after today is not drawn, as get_trend leaves out what is after as_of
        .filter(|r| day_of(r) <= today)
        .collect();
    // a row a band for pregnancy could judge is drawn unassessed for a reader without
    // read:sensitive (issue 432)
    normalize::withhold_pregnancy_assessments(&mut rows, &perm);
    // the engine's order, so the last point here is the one the state flag judges
    rows.sort_by_key(|r| (r.effective_at, r.recorded_at, r.id.to_string()));
    // the window limits what is drawn; the usual level still reads the results before it, as the
    // state flag does
    let (before_window, rows): (Vec<Observation>, Vec<Observation>) = rows
        .into_iter()
        .partition(|r| since.is_some_and(|s| r.effective_at < s));
    let printed_units: BTreeSet<UnitId> = rows.iter().filter(|r| r.value_num.is_some()).map(UnitId::of).collect();
    let has_group = normalize::group_units(&group).is_some();
    let target: Option<String> = if units == "as_reported" {
        if printed_units.len() == 1 {
            printed_units.iter().next().and_then(UnitId::ucum)
        } else if has_group && printed_units.iter().any(|u| u.ucum().is_some()) {
            group_unit(&group, "canonical")
        } else {
            None
        }
    } else {
        group_unit(&group, units)
    };
    // a series printed in several units with none to convert to keeps its most common unit, as
    // get_trend does: the other points are skipped, never drawn on the same axis
    let only_unit: Option<UnitId> = (target.is_none() && printed_units.len() > 1)
        .then(|| most_common_unit(&rows))
        .flatten();
    let target = match &only_unit {
        Some(u) => u.ucum(),
        None => target,
    };
    let in_unit = |r: &Observation| only_unit.as_ref().is_none_or(|u| *u == UnitId::of(r));
    let target_set = non_empty(target.as_deref());
    // the raw issuers mark a change of lab and never leave the server; what a point shows of its
    // issuer is resolved once the points are chosen ([`Shown`])
    let labs = document_issuers(&mut tx, &docs_of(&rows)).await?;
    let labs_before = document_issuers(&mut tx, &docs_of(&before_window)).await?;
    let typed = typed_labs(&mut tx, rows.iter().chain(before_window.iter())).await?;
    // a FHIR source's value is in the code it sent; the bounds are checked against that unit
    let fhir_srcs = fhir_import_srcs(&mut tx, &rows).await?;
    let mut points: Vec<Map<String, Value>> = Vec::new();
    // the row each point was drawn from, in step with `points`
    let mut drawn: Vec<&Observation> = Vec::new();
    let mut skipped = 0usize;
    let mut converted: BTreeSet<String> = BTreeSet::new();
    // each drawn point's method and lab: a change is judged only between equal keys
    let mut previous_key: Option<MethodKey> = None;
    let mut point_keys = Vec::new();
    // every result in the chart's unit with its key, the ones before the window first
    let mut series = Vec::new();
    // Prior non-sensitive exact measurements by group and comparable unit, matching engine::evaluate.
    // Only a point's own group counts: a merged series judges each point as that group's own trend
    // does. Measurements before the window count, in any unit the engine would compare.
    let mut prior_exact: HashSet<(&str, Option<String>)> = HashSet::new();
    for r in &before_window {
        let Some(num) = r.value_num.filter(|_| r.value_cmp.is_none()) else {
            continue;
        };
        if r.sensitivity.is_empty() {
            prior_exact.insert((
                r.alias_group.as_str(),
                ownhealth_rules::comparable_unit(
                    r.value_canonical.is_some(),
                    r.unit_canonical.as_deref(),
                    r.printed_unit.as_deref(),
                )
                .map(str::to_string),
            ));
        }
        // the series draws only the chart's unit
        if !in_unit(r) {
            continue;
        }
        let ucum = r.unit_ucum.as_deref();
        let value = match (target_set, non_empty(ucum)) {
            (Some(t), Some(u)) if u != t => normalize::convert(num, u, t, &group).ok().flatten(),
            _ if target.is_none() || ucum == target.as_deref() => Some(num),
            _ => None,
        };
        let lab = raw_lab(r, &labs_before, &typed);
        if let Some(v) = value {
            series.push((method_key(r.method.as_deref(), r.loinc.as_deref(), lab), v));
        }
    }
    for r in &rows {
        let Some(num) = r.value_num else {
            if r.value_text.is_some() || !r.printed_value.trim().is_empty() {
                let day = day_of(r);
                let mut point = json!({
                    "date": day.format("%Y-%m-%d").to_string(),
                    "value": Value::Null,
                    "unit": r.printed_unit,
                    "printed": r.printed_value,
                    "range": r.printed_ref_range,
                    "ref_low": Value::Null,
                    "ref_high": Value::Null,
                    "flag": r.interpretation,
                    "method": r.method,
                    "loinc": r.loinc,
                    "lab": Value::Null,
                    "method_change": false,
                    "id": r.id,
                    "src": r.src_id,
                    "src_label": Value::Null,
                    "status": Value::Null,
                });
                if let Some(cmp) = &r.value_cmp {
                    point["comparator"] = json!(cmp);
                }
                let assumed = r.assumptions();
                if !assumed.is_empty() {
                    point["assumptions"] = json!(assumed);
                }
                if let Value::Object(m) = point {
                    points.push(m);
                    drawn.push(r);
                    point_keys.push(None);
                }
            }
            continue;
        };
        let p_unit = ownhealth_rules::comparable_unit(
            r.value_canonical.is_some(),
            r.unit_canonical.as_deref(),
            r.printed_unit.as_deref(),
        );
        let p_unit_owned = p_unit.map(str::to_string);
        if !in_unit(r) {
            // a result in another unit is not drawn, yet still makes a later point judgeable
            if r.sensitivity.is_empty() && r.value_cmp.is_none() {
                prior_exact.insert((r.alias_group.as_str(), p_unit_owned));
            }
            skipped += 1;
            continue;
        }
        let ucum = r.unit_ucum.as_deref();
        // stored bounds that cannot judge the value (another scale, out of order) are not drawn
        // the value's unit as rederive and the rules read it: the unit its reviewer corrected it
        // to, else the code its own part of the received resource sent
        let fhir_src = fhir_srcs.get(&r.src_id);
        let source = normalize::value_ucum(
            normalize::ValueSource::stored(fhir_src.is_some(), r, fhir_src.and_then(Option::as_deref)),
            normalize::ReviewedUnit::Stored,
        );
        let (ref_low, ref_high) = if normalize::bounds_judge(
            r.ref_low,
            r.ref_high,
            r.basis(),
            source.as_deref(),
            r.printed_unit.as_deref(),
        ) {
            (r.ref_low, r.ref_high)
        } else {
            (None, None)
        };
        let (value, lo, hi) = match (target_set, non_empty(ucum)) {
            (Some(t), Some(u)) if u != t => {
                converted.insert(u.to_string());
                let conv = |v: Option<_>| -> ApiResult<Option<_>> {
                    match v {
                        Some(v) => Ok(normalize::convert(v, u, t, &group)?),
                        None => Ok(None),
                    }
                };
                (conv(Some(num))?, conv(ref_low)?, conv(ref_high)?)
            }
            _ if target.is_none() || ucum == target.as_deref() => (Some(num), ref_low, ref_high),
            _ => (None, None, None),
        };
        let Some(value) = value else {
            if r.sensitivity.is_empty() && r.value_cmp.is_none() {
                prior_exact.insert((r.alias_group.as_str(), p_unit_owned));
            }
            skipped += 1;
            continue;
        };
        let day = day_of(r);
        // Share the exact same unassessed policy and prior-exact definition with ownhealth-rules.
        let has_ref_bounds = ref_low.is_some() || ref_high.is_some();
        let has_flag =
            ownhealth_rules::normalized_flag(r.interpretation.as_deref(), r.printed_flag.as_deref()).is_some();
        let mut has_prior_exact = prior_exact.contains(&(r.alias_group.as_str(), p_unit_owned.clone()));
        if !has_prior_exact && !has_ref_bounds && !has_flag && r.value_cmp.is_none() {
            has_prior_exact = ownhealth_rules::has_prior_comparable_exact(
                &mut tx,
                profile_id,
                &r.alias_group,
                r.effective_at,
                r.recorded_at,
                r.id,
                p_unit,
                &cats,
            )
            .await?;
        }
        let unassessed =
            ownhealth_rules::is_point_unassessed(has_prior_exact, has_ref_bounds, has_flag, r.value_cmp.is_some());
        // each point's status is judged as of the point itself, never with a later reading of its
        // day and never using observations from categories the caller cannot read
        let point_status = if unassessed {
            Value::Null
        } else {
            status(&mut tx, profile_id, r, day, &cats).await?
        };
        let lab = raw_lab(r, &labs, &typed);
        let key = method_key(r.method.as_deref(), r.loinc.as_deref(), lab);
        let method_change = previous_key.as_ref().is_some_and(|k| *k != key);
        if r.value_cmp.is_none() {
            series.push((key.clone(), value));
            if r.sensitivity.is_empty() {
                prior_exact.insert((r.alias_group.as_str(), p_unit_owned));
            }
        }
        previous_key = Some(key.clone());
        let printed: Vec<&str> = [Some(r.printed_value.as_str()), r.printed_unit.as_deref()]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .collect();
        let point = json!({
            "date": day.format("%Y-%m-%d").to_string(),
            "value": decimal_to_f64(&value),
            "unit": match target_set { Some(t) => json!(pretty_unit(t)), None => json!(displayed_unit(r)) },
            "printed": printed.join(" "),
            "range": r.printed_ref_range,
            "ref_low": lo.map(|v| decimal_to_f64(&v)),
            "ref_high": hi.map(|v| decimal_to_f64(&v)),
            "flag": r.interpretation,
            "method": r.method,
            "loinc": r.loinc,
            "lab": Value::Null,
            "method_change": method_change,
            "id": r.id,
            "src": r.src_id,
            "src_label": Value::Null,
            "status": point_status,
        });
        let mut point = point;
        if let Some(cmp) = &r.value_cmp {
            point["comparator"] = json!(cmp);
        }
        let assumed = r.assumptions();
        if !assumed.is_empty() {
            point["assumptions"] = json!(assumed);
        }
        if let Value::Object(m) = point {
            points.push(m);
            drawn.push(r);
            point_keys.push(Some(key));
        }
    }
    // only now are the points chosen: a row left out (another unit, no value) shows no issuer
    let issuers = Shown::of(&mut tx, &perm, &drawn).await?;
    for (point, r) in points.iter_mut().zip(&drawn) {
        point.insert("lab".into(), issuers.lab(&perm, r));
        point.insert("src_label".into(), issuers.src_label(r));
    }
    let codes: Vec<String> = rows
        .iter()
        .filter_map(|r| non_empty(r.loinc.as_deref()).map(|l| format!("LOINC:{l}")))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let w = ownhealth_core::langs::pick(LIMITS, lang);
    let fill = |t: &str, vars: &[(&str, &str)]| {
        vars.iter()
            .fold(t.to_string(), |t, (k, v)| t.replace(&format!("{{{k}}}"), v))
    };
    let pack = ownhealth_rules::load_pack().ok();
    let mut limitations: Vec<String> = Vec::new();
    let methods: BTreeSet<&str> = rows.iter().filter_map(|r| non_empty(r.method.as_deref())).collect();
    if codes.len() > 1 || methods.len() > 1 {
        for c in &codes {
            let bare = c.strip_prefix("LOINC:").unwrap_or(c);
            let n = points
                .iter()
                .filter(|pt| pt.get("loinc").and_then(Value::as_str) == Some(bare))
                .count();
            if let Some(lc) = tables::loinc_codes().get(bare)
                && n > 0
            {
                let what = if w.own_name {
                    // the LOINC long name is English: the analyte's own name, its method and the code
                    let name = pack
                        .as_ref()
                        .map_or_else(|| lc.alias_group.clone(), |p| p.name(&lc.alias_group, lang));
                    let method = match lc.method.as_str() {
                        "" => String::new(),
                        m => w
                            .methods
                            .iter()
                            .find(|(k, _)| *k == m)
                            .map_or_else(|| format!(", {m}"), |(_, t)| (*t).to_string()),
                    };
                    format!("{name}{method}")
                } else {
                    lc.long_name.clone()
                };
                let t = w.point[usize::from(n != 1)];
                let n = n.to_string();
                limitations.push(fill(
                    t,
                    &[("n", &n), ("what", &what), ("code", c.as_str()), ("bare", bare)],
                ));
            }
        }
    }
    let ranges: BTreeSet<&str> = rows
        .iter()
        .filter_map(|r| non_empty(r.printed_ref_range.as_deref()))
        .collect();
    if ranges.len() > 1 {
        limitations.push(w.ranges.into());
    }
    // the unit the chart is drawn in: one it converts to, else the printed unit it kept
    let target_pretty = || match (&target, &only_unit) {
        (Some(t), _) => pretty_unit(t),
        (None, Some(UnitId::Printed(Some(p)))) => p.clone(),
        _ => "None".into(),
    };
    for u in &converted {
        let m = tables::molar().get(&group).filter(|m| m.g_per_mol.is_some());
        let mass = m.map(|m| py_float(m.g_per_mol_text.parse::<f64>().unwrap_or(f64::NAN)));
        let how = match (m, &mass) {
            (Some(m), Some(g)) => {
                let species = if w.formula {
                    formula(&m.species).to_string()
                } else {
                    m.species.clone()
                };
                let g = ownhealth_rules::num::localized(g, lang);
                fill(w.molar, &[("species", &species), ("g", &g)])
            }
            _ => String::new(),
        };
        limitations.push(fill(
            w.converted,
            &[
                ("from", pretty_unit(u).as_str()),
                ("to", target_pretty().as_str()),
                ("how", how.as_str()),
            ],
        ));
    }
    if skipped > 0 {
        let t = target_pretty();
        let one = w.skipped[usize::from(skipped != 1)];
        limitations.push(fill(one, &[("n", skipped.to_string().as_str()), ("t", t.as_str())]));
    }
    let mut annotations: Vec<Value> = Vec::new();
    if perm.has("read:records") {
        // the medicine marks read the records: a break-glass read:records is used here
        perm.record_read(&["read:records"]);
        let meds = list_records(
            &mut tx,
            "medication",
            profile_id,
            None,
            perm.may_read_sensitive("read:records"),
        )
        .await?;
        let date = |m: &Map<String, Value>, k: &str| {
            m.get(k)
                .and_then(Value::as_str)
                .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
        };
        for m in &meds {
            let Some(started) = date(m, "started") else { continue };
            let stopped = date(m, "stopped");
            // stopped or on hold with no stop date: not running, and its end is not known (the chart
            // never draws it to today)
            let end_unknown =
                stopped.is_none() && matches!(m.get("med_status").and_then(Value::as_str), Some("stopped" | "on_hold"));
            let last = stopped.unwrap_or(if end_unknown { started } else { today });
            if start.is_none_or(|s| last >= s) {
                let label: Vec<&str> = ["name", "strength"]
                    .iter()
                    .filter_map(|k| m.get(*k).and_then(Value::as_str))
                    .filter(|s| !s.is_empty())
                    .collect();
                let mut a = json!({
                    "date": started.format("%Y-%m-%d").to_string(),
                    "end": stopped.map(|d| d.format("%Y-%m-%d").to_string()),
                    "label": label.join(" "),
                    "src": m.get("src_id").cloned().unwrap_or(Value::Null),
                });
                if end_unknown {
                    a["end_unknown"] = json!(true);
                }
                annotations.push(a);
            }
        }
        annotations.sort_by(|a, b| a["date"].as_str().cmp(&b["date"].as_str()));
    }
    let pack = ownhealth_rules::load_pack().map_err(Error::from)?;
    let rule_for = |kind: &'static str| {
        pack.rules_of(kind).find(|r| {
            r.get("match")
                .and_then(Value::as_array)
                .is_some_and(|m| m.iter().any(|x| x.as_str() == Some(group.as_str())))
        })
    };
    let rcv_rule = rule_for("rcv");
    let rcv_pct: Option<f64> = rcv_rule.and_then(|r| ownhealth_rules::engine::rcv_percent(r).parse::<f64>().ok());
    let (mut last_vs_prev, mut exceeds_rcv) = (Value::Null, Value::Null);
    let measured_value = |p: &Map<String, Value>| {
        p.get("value")
            .filter(|_| !p.contains_key("comparator"))
            .and_then(Value::as_f64)
    };
    let previous = points
        .len()
        .checked_sub(1)
        .and_then(|last| points[..last].iter().rposition(|p| measured_value(p).is_some()));
    let last = points.last().and_then(measured_value);
    let last_switched = last.is_some()
        && previous.is_some_and(|i| {
            point_keys[i].is_some()
                && point_keys
                    .last()
                    .is_some_and(|key| key.is_some() && *key != point_keys[i])
        });
    if let Some(prev) = previous.and_then(|i| measured_value(&points[i]))
        && let Some(last) = last
        && prev != 0.0
    {
        let change = (last - prev) / prev * 100.0;
        last_vs_prev = json!(round1(change));
        if let Some(rcv) = rcv_pct
            && !last_switched
        {
            exceeds_rcv = json!(change.abs() > rcv);
        }
    }
    if last_switched && rcv_pct.is_some() {
        limitations.push(w.switched.into());
    }
    // the person's usual level before the last point, from the earlier points of the same key
    let baseline = match (rule_for("baseline"), rcv_rule, series.split_last()) {
        // no chart unit (a last result printed with none): nothing to compare the history in
        (Some(rule), Some(cvs), Some(((key, v), earlier))) if last.is_some() && target_set.is_some() => {
            let earlier: Vec<_> = earlier.iter().filter(|(k, _)| k == key).map(|(_, x)| *x).collect();
            ownhealth_rules::engine::baseline_band(rule, cvs, &earlier).map(|b| {
                let f = |d| decimal_to_f64(&ownhealth_rules::num::quantize(d, 2));
                json!({
                    "set_point": f(b.set_point), "low": f(b.low), "high": f(b.high), "n": b.n,
                    "outside": *v < b.low || *v > b.high, "rule": rule.get("id"), "cite": rule.get("cite"),
                })
            })
        }
        _ => None,
    };
    let mut options: Vec<String> = Vec::new();
    for key in ["canonical", "si", "conventional"] {
        if let Some(u) = has_group.then(|| group_unit(&group, key)).flatten() {
            let pu = pretty_unit(&u);
            if !options.contains(&pu) {
                options.push(pu);
            }
        }
    }
    // the lab part of an unmapped group shows only with the scope of every report behind it
    let shown_group = groups_shown(&mut tx, &perm, profile_id, std::slice::from_ref(&group))
        .await?
        .remove(&group)
        .unwrap_or_else(|| issuer::group_without_issuer(&group));
    audit(&mut tx, &caller.0, &perm, "read", &rows, None).await?;
    tx.commit().await?;
    let name = non_empty(normalize::display_name(&group, lang).as_deref())
        .map(String::from)
        .unwrap_or_else(|| {
            rows.first()
                .map_or_else(|| shown_group.clone(), |r| r.printed_name.clone())
        });
    let unit = match target_set {
        Some(t) => json!(pretty_unit(t)),
        None => rows
            .iter()
            .find(|r| in_unit(r))
            .map_or(json!(""), |r| json!(displayed_unit(r))),
    };
    Ok(Json(json!({
        "name": name,
        "alias_group": shown_group,
        "codes": codes,
        "unit": unit,
        "unit_options": options,
        "points": points,
        "annotations": annotations,
        "stats": {
            "n": points.len(),
            "last_vs_previous_pct": last_vs_prev,
            "rcv_pct": rcv_pct,
            "exceeds_rcv": exceeds_rcv,
            "method_change": last_switched,
            "cv_i": rcv_rule.and_then(|r| r.get("cv_i")),
            "cv_a": rcv_rule.and_then(|r| r.get("cv_a")),
            "rcv_cite": rcv_rule.and_then(|r| r.get("cite")),
            "baseline": baseline,
        },
        "limitations": limitations,
    })))
}

async fn add_alias(State(rt): State<Runtime>, caller: Caller, body: axum::body::Bytes) -> Answer {
    let body: Value = serde_json::from_slice(&body)
        .map_err(|_| invalid("json_invalid", &["body"], "JSON decode error", Value::Null))?;
    let field = |k: &str| body.get(k).and_then(Value::as_str);
    for k in ["profile", "alias", "alias_group"] {
        match body.get(k) {
            None => return Err(invalid("missing", &["body", k], "Field required", body.clone())),
            Some(Value::String(_)) => {}
            Some(v) => {
                return Err(invalid(
                    "string_type",
                    &["body", k],
                    "Input should be a valid string",
                    v.clone(),
                ));
            }
        }
    }
    for k in ["lang", "loinc", "unit", "specimen", "scope"] {
        if let Some(v) = body.get(k).filter(|v| !v.is_null() && !v.is_string()) {
            return Err(invalid(
                "string_type",
                &["body", k],
                "Input should be a valid string",
                v.clone(),
            ));
        }
    }
    if let Some(l) = field("lang").filter(|l| !tables::LANGS.contains(l)) {
        return Err(invalid(
            "literal_error",
            &["body", "lang"],
            "Input should be 'es', 'en', 'de' or 'fr'",
            json!(l),
        ));
    }
    // An alias is for the profile under review unless the reviewer shares it with the household,
    // which needs review access to every profile in it.
    let shared = match field("scope") {
        None | Some("profile") => false,
        Some("household") => true,
        Some(other) => {
            return Err(invalid(
                "literal_error",
                &["body", "scope"],
                "Input should be 'profile' or 'household'",
                json!(other),
            ));
        }
    };
    let (profile, alias, alias_group) = (
        field("profile").unwrap_or_default(),
        field("alias").unwrap_or_default(),
        field("alias_group").unwrap_or_default(),
    );
    let principal = &caller.0;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, profile, None, Some("review")).await?;
    let household_id = perm.profile.household_id;
    let targets: Vec<Uuid> = if shared {
        sqlx::query_scalar("select id from profile where household_id = $1 order by id")
            .bind(household_id)
            .fetch_all(&mut *tx)
            .await?
    } else {
        vec![perm.profile.id]
    };
    // Keep each ordinary grant stable through the alias write and re-derivation.
    for &id in &targets {
        let grant = lock_own_permission(&mut tx, principal, id).await?;
        if grant.profile.household_id != household_id || !grant.can("review") {
            return Err(Error::access_denied(
                "insufficient_scope",
                "Sharing an alias with the household needs review access to every profile in it.",
            )
            .into());
        }
    }
    let alias_id = normalize::add_alias(
        &mut tx,
        &AliasIn {
            household_id,
            profile_id: (!shared).then_some(perm.profile.id),
            alias,
            alias_group,
            lang: field("lang"),
            added_by: principal.user_id,
            unit: field("unit"),
            specimen: field("specimen"),
            loinc: field("loinc"),
        },
    )
    .await
    .map_err(|e| match e {
        Error::Invalid(m) => Failure::Api(bad_input(m)),
        other => Failure::Api(other.into()),
    })?;
    // re-derive exactly the profiles the alias now applies to
    let mut changed = 0i64;
    for id in targets {
        changed += normalize::rederive(&mut tx, Some(id), None).await?;
    }
    let mut ev = AuditEvent::new(principal.actor_kind(), via(principal), "alias_add");
    ev.actor_id = principal.user_id;
    ev.token_id = principal.token_id;
    ev.profile_id = Some(perm.profile.id);
    ev.resource_type = Some("analyte_alias".into());
    ev.resource_ids = Some(vec![alias_id.to_string()]);
    ev.args_summary = Some(hash_arg(alias));
    write_audit(&mut tx, &ev).await?;
    tx.commit().await?;
    Ok(Json(
        json!({"id": alias_id, "alias_group": alias_group, "rederived": changed}),
    ))
}
