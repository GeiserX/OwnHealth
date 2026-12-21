//! Family patterns (`data/family/patterns.yaml`): what the person's own family history shows that a
//! guideline names, such as a parent with heart disease before 55. The result is the
//! ownhealth.family/v1 document, computed on read and never stored:
//!
//! ```text
//! {schema, profile, as_of, rules: "<file> <version>", items, hints?, family_hash}
//! item = {rule, status, basis, source, cite, members: [id], rel: [RoleCode], kinds: [kind], src: [src id], reason_code}
//! hint = {rule, category, rel: RoleCode, analyte | gene | withheld, basis, source, cite}
//! ```
//!
//! `hints` (data/family/hints.yaml, at the end of this file) are present only when one fires: a
//! relative who shares their results with this profile (`family_share`) and meets a cited test.
//!
//! A rule matches the condition `kind` only, never free text: a condition of kind `other` never
//! counts. Only relatives the caller may read feed a pattern: a row with a sensitivity tag needs
//! read:sensitive, and a relative linked to a profile the caller cannot read (the pedigree masks it)
//! counts for nothing. The document holds codes and ids only, so every language and identity mode
//! gets the same `family_hash`; `render` adds the words in es and en.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use chrono::{DateTime, NaiveDate, Utc};
use ownhealth_core::Result;
use ownhealth_core::access::{Permission, Principal, effective_permission};
use ownhealth_core::canonical::canonical_json;
use ownhealth_core::family::gate as family_gate;
use ownhealth_core::family::{Catalog, FamilyCondition};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use sqlx::types::Json;
use uuid::Uuid;

use crate::cited::{self, CitedError};
use crate::engine::{day_end, iso};

pub const SCHEMA: &str = "ownhealth.family/v1";
const FILE: &str = "patterns.yaml";
const SHIPPED: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../data/family/patterns.yaml"
));
const BASES: [&str; 2] = ["guideline", "pack_default"];
const SIDES: [&str; 2] = ["paternal", "maternal"];
/// The relatives of the proband's own branch who share both of the proband's sides: full siblings and
/// the proband's descendants. A half-sibling, a parent of unknown side (PRN), a niece or a nephew may
/// share only one, and which one is not known, so for a same-side count they sit on neither.
const BOTH_SIDES: [&str; 8] = ["BRO", "SIS", "SIB", "SON", "DAU", "CHILD", "GRNDSON", "GRNDDAU"];
/// How many patterns the `family` section of get_health_status lists; the rest are counted.
pub const STATUS_TOP: usize = 3;
/// The kinds that say nothing without their detail text (which condition, which cancer, which gene),
/// so two relatives with one of them need not share a condition. `same_kind` never counts them. The
/// UI keeps the same list (ui/src/lib/logic/pedigree.ts, DETAIL_REQUIRED); a test holds the two equal.
pub const DETAIL_KINDS: [&str; 3] = ["other", "cancer_other", "hereditary_variant"];

/// One clause of a rule; the rule fires when any clause matches.
#[derive(Debug, Clone)]
pub struct Clause {
    pub relationships: Vec<String>,
    pub degree: Vec<i32>,
    /// Empty with `same_kind`: every kind but the detail kinds (`DETAIL_KINDS`), counted kind by kind.
    pub kinds: Vec<String>,
    pub same_kind: bool,
    pub sex: Option<String>,
    /// (male, female) onset age a condition must be below.
    pub before: Option<(i32, i32)>,
    pub count: usize,
    pub same_side: bool,
}

#[derive(Debug, Clone)]
pub struct Rule {
    pub id: String,
    pub source: String,
    pub basis: String,
    pub cite: String,
    pub any: Vec<Clause>,
}

#[derive(Debug, Clone)]
pub struct Patterns {
    pub version: String,
    pub rules: Vec<Rule>,
    pub templates: Value,
}

fn err(what: impl std::fmt::Display) -> CitedError {
    CitedError(format!("{FILE}: {what}"))
}

/// An absent list is empty; a present one must be a list of strings.
fn strings(v: Option<&Value>) -> Option<Vec<String>> {
    let Some(v) = v else { return Some(Vec::new()) };
    v.as_array()?.iter().map(|x| x.as_str().map(str::to_string)).collect()
}

/// An absent flag is false; a present one must be true or false.
fn flag(v: Option<&Value>) -> Option<bool> {
    v.map_or(Some(false), Value::as_bool)
}

fn clause(rule: &str, i: usize, v: &Value, cat: &Catalog) -> std::result::Result<Clause, CitedError> {
    let at = |what: &str| err(format!("{rule} any[{i}]: {what}"));
    let m = v.as_object().ok_or_else(|| at("is not a mapping"))?;
    for k in m.keys() {
        if ![
            "relationships",
            "degree",
            "kinds",
            "same_kind",
            "sex",
            "before",
            "count",
            "same_side",
        ]
        .contains(&k.as_str())
        {
            return Err(at(&format!("unknown key {k}")));
        }
    }
    let relationships = strings(m.get("relationships")).ok_or_else(|| at("relationships is a list of strings"))?;
    for r in &relationships {
        match cat.relationship(r) {
            Some(row) if row.degree > 0 => {}
            Some(_) => return Err(at(&format!("{r} is not a blood relative"))),
            None => return Err(at(&format!("unknown relationship {r}"))),
        }
    }
    let degree: Vec<i32> = match m.get("degree") {
        None => vec![1, 2],
        Some(v) => v
            .as_array()
            .ok_or_else(|| at("degree is not a list"))?
            .iter()
            .map(|d| {
                d.as_i64()
                    .and_then(|d| i32::try_from(d).ok())
                    .filter(|d| (1..=3).contains(d))
                    .ok_or_else(|| at("degree is 1, 2 or 3"))
            })
            .collect::<std::result::Result<_, _>>()?,
    };
    let kinds = strings(m.get("kinds")).ok_or_else(|| at("kinds is a list of strings"))?;
    let same_kind = flag(m.get("same_kind")).ok_or_else(|| at("same_kind is true or false"))?;
    if same_kind == !kinds.is_empty() {
        return Err(at("needs either kinds or same_kind"));
    }
    for k in &kinds {
        // a free-text condition never counts: `other` holds no comparable kind
        if k == "other" || cat.condition(k).is_none() {
            return Err(at(&format!("kind {k} cannot be matched")));
        }
    }
    let sex = match m.get("sex") {
        None => None,
        Some(s) => Some(
            s.as_str()
                .filter(|s| ["female", "male"].contains(s))
                .ok_or_else(|| at("sex is female or male"))?
                .to_string(),
        ),
    };
    let before = match m.get("before") {
        None => None,
        Some(b) => {
            let age = |k: &str| {
                b.get(k)
                    .and_then(Value::as_i64)
                    .and_then(|a| i32::try_from(a).ok())
                    .filter(|a| (1..=130).contains(a))
                    .ok_or_else(|| at(&format!("before.{k} is an age")))
            };
            Some((age("male")?, age("female")?))
        }
    };
    let count = match m.get("count") {
        None => 1,
        Some(c) => c
            .as_u64()
            .and_then(|c| usize::try_from(c).ok())
            .filter(|c| *c >= 1)
            .ok_or_else(|| at("count is 1 or more"))?,
    };
    let same_side = flag(m.get("same_side")).ok_or_else(|| at("same_side is true or false"))?;
    Ok(Clause {
        relationships,
        degree,
        kinds,
        same_kind,
        sex,
        before,
        count,
        same_side,
    })
}

/// Check one patterns file against the family catalog.
pub fn parse(bytes: &[u8], cat: &Catalog) -> std::result::Result<Patterns, CitedError> {
    let file = cited::load_bytes(std::path::Path::new(FILE), bytes)?;
    let templates = file.doc.get("templates").cloned().unwrap_or(Value::Null);
    let mut seen = BTreeSet::new();
    let mut rules = Vec::new();
    for row in &file.rows {
        let id = row
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| err("a row has no id"))?
            .to_string();
        if !seen.insert(id.clone()) {
            return Err(err(format!("{id} appears twice")));
        }
        let field = |k: &str| {
            row.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .ok_or_else(|| err(format!("{id}: no {k}")))
        };
        let basis = field("basis")?;
        if !BASES.contains(&basis.as_str()) {
            return Err(err(format!("{id}: unknown basis {basis}")));
        }
        for part in ["title", "why"] {
            if templates.get(part).and_then(|t| t.get(&id)).is_none() {
                return Err(err(format!("{id}: no {part} template")));
            }
        }
        let any = row
            .get("any")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .ok_or_else(|| err(format!("{id}: no clauses under any")))?
            .iter()
            .enumerate()
            .map(|(i, c)| clause(&id, i, c, cat))
            .collect::<std::result::Result<_, _>>()?;
        rules.push(Rule {
            source: field("source")?,
            cite: field("cite")?,
            basis,
            id,
            any,
        });
    }
    Ok(Patterns {
        version: file.version,
        rules,
        templates,
    })
}

/// The shipped file, read once.
pub fn load() -> Result<&'static Patterns> {
    static LOADED: OnceLock<std::result::Result<Patterns, String>> = OnceLock::new();
    LOADED
        .get_or_init(|| {
            let cat = ownhealth_core::family::catalog().map_err(|e| e.to_string())?;
            parse(SHIPPED.as_bytes(), cat).map_err(|e| e.0)
        })
        .as_ref()
        .map_err(|e| ownhealth_core::Error::Other(anyhow::anyhow!("family patterns: {e}")))
}

// ---------------------------------------------------------------- evaluation ----

/// One relative as a pattern sees it.
#[derive(Debug, Clone)]
pub struct Relative {
    pub id: Uuid,
    pub relationship: String,
    pub sex: Option<String>,
    pub conditions: Vec<FamilyCondition>,
    pub src: Option<String>,
}

/// One relative a clause matched, with the kind and the onset age of the condition that matched.
struct Hit<'a> {
    rel: &'a Relative,
    kind: &'a str,
    onset: Option<i32>,
}

/// A condition that fires a pattern: its relative's id, its kind and its onset age. The rules read
/// nothing else of a condition, so two conditions of one relative that share all three fire alike.
pub type Fired = (Uuid, String, Option<i32>);

/// The onset age a relative's condition must be below: by their sex, the lower one when unknown.
fn limit(before: (i32, i32), sex: Option<&str>) -> i32 {
    match sex {
        Some("male") => before.0,
        Some("female") => before.1,
        _ => before.0.min(before.1),
    }
}

/// What one clause matched: (relative id, kind) pairs that fire it, and the relatives with a
/// matching kind but no onset age.
struct Run {
    fired: BTreeSet<Fired>,
    undated: BTreeSet<Uuid>,
}

fn run(c: &Clause, cat: &Catalog, relatives: &[Relative]) -> Run {
    let mut hits: Vec<Hit<'_>> = Vec::new();
    let mut undated = BTreeSet::new();
    for r in relatives {
        let Some(row) = cat.relationship(&r.relationship) else {
            continue;
        };
        let blood = row.degree > 0 && c.degree.contains(&row.degree);
        if !(blood && (c.relationships.is_empty() || c.relationships.contains(&r.relationship))) {
            continue;
        }
        if c.sex.as_deref().is_some_and(|s| r.sex.as_deref() != Some(s)) {
            continue;
        }
        for cond in &r.conditions {
            let kind = cond.kind.as_str();
            let wanted = if c.same_kind {
                !DETAIL_KINDS.contains(&kind) && cat.condition(kind).is_some()
            } else {
                c.kinds.iter().any(|k| k == kind)
            };
            if !wanted {
                continue;
            }
            match (c.before, cond.onset_age) {
                (None, _) => hits.push(Hit {
                    rel: r,
                    kind,
                    onset: cond.onset_age,
                }),
                (Some(b), Some(age)) if age < limit(b, r.sex.as_deref()) => hits.push(Hit {
                    rel: r,
                    kind,
                    onset: cond.onset_age,
                }),
                (Some(_), Some(_)) => {}
                (Some(_), None) => {
                    undated.insert(r.id);
                }
            }
        }
    }
    // the groups a count is reached in: one per (kind with same_kind) x (side with same_side)
    let mut groups: BTreeMap<(String, String), BTreeSet<Fired>> = BTreeMap::new();
    for h in &hits {
        let kind = if c.same_kind { h.kind } else { "" };
        let side = cat.relationship(&h.rel.relationship).map_or("", |r| r.side.as_str());
        let sides: Vec<&str> = match (c.same_side, side) {
            (false, _) => vec![""],
            (true, "own") if BOTH_SIDES.contains(&h.rel.relationship.as_str()) => SIDES.to_vec(),
            // a half-sibling or a parent of unknown side: the side is not known
            (true, "own") => Vec::new(),
            (true, s) => vec![s],
        };
        for s in sides {
            groups.entry((kind.to_string(), s.to_string())).or_default().insert((
                h.rel.id,
                h.kind.to_string(),
                h.onset,
            ));
        }
    }
    let fired = groups
        .into_values()
        .filter(|g| g.iter().map(|(id, _, _)| id).collect::<BTreeSet<_>>().len() >= c.count)
        .flatten()
        .collect();
    Run { fired, undated }
}

fn drop_nulls(v: Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k, drop_nulls(v)))
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.into_iter().map(drop_nulls).collect()),
        other => other,
    }
}

/// Every clause of `rule` over the relatives together: the conditions that fire it, and the
/// relatives it could not check.
fn fire(rule: &Rule, cat: &Catalog, relatives: &[Relative]) -> Run {
    let mut all = Run {
        fired: BTreeSet::new(),
        undated: BTreeSet::new(),
    };
    for c in &rule.any {
        let r = run(c, cat, relatives);
        all.fired.extend(r.fired);
        all.undated.extend(r.undated);
    }
    all
}

/// Each present pattern's firing conditions, by rule id. An item's `kinds` joins every relative's:
/// a father named for a heart attack at 50 may also have a stroke at 80 that fires nothing while
/// the mother's stroke at 50 does, so a screen that prints a relative's details reads which of
/// their conditions count from here.
pub fn hits(relatives: &[Relative]) -> Result<BTreeMap<String, BTreeSet<Fired>>> {
    let pat = load()?;
    let cat = ownhealth_core::family::catalog()?;
    Ok(pat
        .rules
        .iter()
        .map(|r| (r.id.clone(), fire(r, cat, relatives).fired))
        .filter(|(_, f)| !f.is_empty())
        .collect())
}

/// One rule over the relatives: a pattern that is present, one that cannot be checked because an
/// onset age is missing, or nothing.
fn item(rule: &Rule, cat: &Catalog, relatives: &[Relative]) -> Option<Value> {
    let Run { fired, undated } = fire(rule, cat, relatives);
    let mut kinds: Vec<&str> = fired.iter().map(|(_, k, _)| k.as_str()).collect();
    kinds.sort_unstable();
    kinds.dedup();
    let (status, ids, reason) = if !fired.is_empty() {
        ("present", fired.iter().map(|(id, _, _)| *id).collect(), None)
    } else if !undated.is_empty() {
        ("not_assessed", undated, Some("no_onset_age"))
    } else {
        return None;
    };
    // drawing order: oldest generation first, then left to right, then id
    let mut members: Vec<&Relative> = relatives.iter().filter(|r| ids.contains(&r.id)).collect();
    let place = |r: &Relative| {
        cat.relationship(&r.relationship)
            .map_or((i32::MAX, i32::MAX), |x| (x.generation, x.slot))
    };
    members.sort_by(|a, b| place(a).cmp(&place(b)).then_with(|| a.id.cmp(&b.id)));
    let rel: Vec<&str> = members.iter().map(|r| r.relationship.as_str()).collect();
    let mut src: Vec<&str> = members.iter().filter_map(|r| r.src.as_deref()).collect();
    src.sort_unstable();
    src.dedup();
    Some(drop_nulls(json!({
        "rule": rule.id,
        "status": status,
        "reason_code": reason,
        "basis": rule.basis,
        "source": rule.source,
        "cite": rule.cite,
        "members": members.iter().map(|r| r.id).collect::<Vec<_>>(),
        "rel": rel,
        "kinds": kinds,
        "src": src,
    })))
}

/// The hash of a family document, as `state_hash` hashes the state body.
pub fn family_hash(doc: &Value) -> Result<String> {
    let mut clean = doc.clone();
    if let Some(m) = clean.as_object_mut() {
        m.shift_remove("family_hash");
    }
    let bytes = canonical_json(&clean).map_err(|e| ownhealth_core::Error::Other(anyhow::anyhow!("{e}")))?;
    Ok(format!("sha256:{}", hex::encode(Sha256::digest(bytes))))
}

/// The document for one profile's relatives, in rule order: present patterns first.
pub fn document(profile: &str, as_of: NaiveDate, relatives: &[Relative]) -> Result<Value> {
    let pat = load()?;
    let cat = ownhealth_core::family::catalog()?;
    document_with(pat, cat, profile, as_of, relatives)
}

/// `document` with a given patterns file (tests feed a mutated one).
pub fn document_with(
    pat: &Patterns,
    cat: &Catalog,
    profile: &str,
    as_of: NaiveDate,
    relatives: &[Relative],
) -> Result<Value> {
    let mut items: Vec<Value> = pat.rules.iter().filter_map(|r| item(r, cat, relatives)).collect();
    // stable sort: present before not_assessed, rule order inside each
    items.sort_by_key(|i| i["status"] != "present");
    let mut doc = json!({
        "schema": SCHEMA,
        "profile": profile,
        "as_of": iso(as_of),
        "rules": format!("{FILE} {}", pat.version),
        "items": items,
    });
    let hash = family_hash(&doc)?;
    if let Some(m) = doc.as_object_mut() {
        m.insert("family_hash".into(), json!(hash));
    }
    Ok(doc)
}

type Row = (
    Uuid,
    String,
    Option<String>,
    Json<Vec<FamilyCondition>>,
    String,
    Option<Uuid>,
    bool,
    bool,
);

pub(crate) enum LinkedAccess {
    Effective,
    Ordinary,
}

/// The relatives of one profile the caller may read, as the store knew them at the end of `as_of`:
/// sensitive rows only when `sensitive` (`Permission::may_read_sensitive("read:records")`), and no
/// relative linked to a profile the caller cannot read (read:records there). Exports restrict
/// linked profiles to the caller's ordinary grant. A shared ancestor's facts need the caller's own
/// read:sensitive when the cutoff revision or the current one is sensitive, as in
/// `family_ancestor_revision_access`.
pub(crate) async fn relatives(
    conn: &mut PgConnection,
    principal: &Principal,
    profile_id: Uuid,
    sensitive: bool,
    as_of: NaiveDate,
    linked_access: LinkedAccess,
) -> Result<Vec<Relative>> {
    let sql = format!(
        "select m.id, m.relationship, m.sex_at_birth, m.conditions, m.src_id, l.linked_profile_id, m.ancestor_id is not null, \
                access.sensitive \
         from family_member m join family_member_access access on access.id = m.id
         left join family_member_link l on l.family_member_id = m.id \
         where m.profile_id = $1 and ($3 or not access.sensitive) and {} \
         order by m.recorded_at, m.id",
        ownhealth_core::lifecycle::visible_sql("m", "$2")
    );
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(day_end(as_of))
        .bind(sensitive)
        .fetch_all(&mut *conn)
        .await?;
    let own_permission = if rows.iter().any(|(_, _, _, _, _, _, shared, _)| *shared) {
        Some(
            effective_permission(&mut *conn, principal, profile_id)
                .await?
                .own_only(),
        )
    } else {
        None
    };
    let mut out = Vec::with_capacity(rows.len());
    for (id, relationship, mut sex, mut conditions, link_source, linked, shared, _) in rows {
        let src = if shared {
            // The facts at the cutoff and the current sensitivity come from one statement, so a
            // revision written between two reads cannot pair old facts with a stale sensitivity.
            // The gate fills the facts at the cutoff and checks the caller's own grant against
            // their sensitivity now and at the cutoff.
            let Some(own) = own_permission.as_ref() else {
                continue;
            };
            let Some(row) = family_gate::relative(conn, own, id, Some(day_end(as_of))).await? else {
                continue;
            };
            // Historical facts remain available through current links only.
            if row.status != "current" || (row.is_sensitive() && !sensitive) {
                continue;
            }
            let src = row.citation().map(str::to_owned);
            sex = row.sex_at_birth;
            conditions = row.conditions;
            src
        } else {
            Some(link_source)
        };
        if let Some(linked) = linked {
            let readable = match effective_permission(&mut *conn, principal, linked).await {
                Ok(perm) => match linked_access {
                    LinkedAccess::Ordinary => perm.own_only().has("read:records"),
                    LinkedAccess::Effective => {
                        let readable = perm.has("read:records");
                        if readable {
                            perm.record_read(&["read:records"]);
                        }
                        readable
                    }
                },
                Err(ownhealth_core::Error::AccessDenied { .. }) => false,
                Err(e) => return Err(e),
            };
            if !readable {
                continue;
            }
        }
        out.push(Relative {
            id,
            relationship,
            sex,
            conditions: conditions.0,
            src,
        });
    }
    Ok(out)
}

/// The document of one profile for one caller. Every pattern and hint is a record: without
/// read:records there is none.
pub async fn build_document(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &ownhealth_core::access::Permission,
    as_of: NaiveDate,
) -> Result<Value> {
    Ok(build(conn, principal, perm, as_of).await?.0)
}

/// `build_document` rendered for the Family screen: every present item also carries `hits`, the
/// conditions that fire it (`{member, kind, onset_age}`), so the patterns card prints a relative's
/// detail only for those. The hits are outside the hashed document: `family_hash` stays.
pub async fn build_rendered(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &ownhealth_core::access::Permission,
    as_of: NaiveDate,
) -> Result<Value> {
    let (doc, rel) = build(conn, principal, perm, as_of).await?;
    let hits = hits(&rel)?;
    let mut out = render(&doc)?;
    for it in out["items"].as_array_mut().into_iter().flatten() {
        let Some(pairs) = it["rule"]
            .as_str()
            .filter(|_| it["status"] == "present")
            .and_then(|r| hits.get(r))
        else {
            continue;
        };
        let list: Vec<Value> = pairs
            .iter()
            .map(|(id, kind, onset)| json!({"member": id, "kind": kind, "onset_age": onset}))
            .collect();
        if let Some(m) = it.as_object_mut() {
            m.insert("hits".into(), Value::Array(list));
        }
    }
    Ok(out)
}

/// The document and the relatives it was built from.
async fn build(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &ownhealth_core::access::Permission,
    as_of: NaiveDate,
) -> Result<(Value, Vec<Relative>)> {
    let profile = &perm.profile;
    let rel = if perm.has("read:records") {
        perm.record_read(&["read:records"]);
        let sensitive = perm.may_read_sensitive("read:records");
        relatives(conn, principal, profile.id, sensitive, as_of, LinkedAccess::Effective).await?
    } else {
        Vec::new()
    };
    let doc = document(&profile.slug, as_of, &rel)?;
    let hints = hints(conn, principal, perm, as_of).await?;
    Ok((with_hints(doc, hints)?, rel))
}

/// The words of one template in every registry language, as the pedigree's labels are.
fn both(v: Option<&Value>) -> Value {
    ownhealth_core::langs::per_lang(|l| v.and_then(|v| v.get(l)).cloned().unwrap_or(Value::Null))
}

/// The document with its words: every item gains `title` and `why`, and `reason` for one that could
/// not be checked, each with one text per registry language so the screen can switch language without a new request.
pub fn render(doc: &Value) -> Result<Value> {
    let pat = load()?;
    let t = |part: &str, key: &str| both(pat.templates.get(part).and_then(|p| p.get(key)));
    let mut out = doc.as_object().cloned().unwrap_or_default();
    let items: Vec<Value> = doc["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|it| {
            let mut m = it.as_object().cloned().unwrap_or_default();
            let rule = it["rule"].as_str().unwrap_or_default();
            m.insert("title".into(), t("title", rule));
            m.insert("why".into(), t("why", rule));
            if let Some(code) = it["reason_code"].as_str() {
                m.insert("reason".into(), t("reasons", code));
            }
            Value::Object(m)
        })
        .collect();
    out.insert("items".into(), Value::Array(items));
    if let Some(hints) = doc["hints"].as_array() {
        let rules = load_hints()?;
        out.insert("hints".into(), hints.iter().map(|h| render_hint(rules, h)).collect());
    }
    Ok(Value::Object(out))
}

/// Hex digits of `family_hash` the status section carries, as `family_hash12`.
pub const STATUS_HASH_HEX: usize = 12;

/// How many relationship codes one item of the `family` status section names; `rel_total` counts
/// the rest, so a large family cannot push the 2 KB page over.
pub const STATUS_REL: usize = 4;

/// The `family` section of get_health_status, by rule id and RoleCode only (no URLs, no names):
/// - `items`: the first `STATUS_TOP` present patterns, each flat so the text form prints one line per
///   pattern: `rule`, `rel` (its distinct RoleCodes in drawing order, at most `STATUS_REL`, joined by
///   spaces) and `rel_total` when it has more;
/// - `pattern_total` when more patterns are present than it lists;
/// - `not_assessed`: the rule ids that could not be checked (an onset age is missing), so a reader
///   can tell "no pattern" from "could not check";
/// - `family_hash12`: the first `STATUS_HASH_HEX` hex digits of the document's `family_hash`, enough to
///   tell that the patterns changed. The whole hash does not fit beside a full demo page in 2 KB, and
///   the key is not `family_hash` so no client mistakes it for the whole one.
///
/// - `hints`: the first `STATUS_HINTS` hints, each `rule`, `rel` and `gene` (or `withheld: true`
///   when the gene is withheld); a lab hint's analyte is its rule's. `hint_total` when there are more.
///
/// None when no pattern is present or not assessed and no hint fires: the 2 KB page spends nothing on
/// an empty list.
pub fn status_section(doc: &Value) -> Option<Value> {
    let all: Vec<&Value> = doc["items"].as_array().into_iter().flatten().collect();
    let with = |status: &str| -> Vec<&Value> { all.iter().copied().filter(|i| i["status"] == status).collect() };
    let present = with("present");
    let unchecked: Vec<&Value> = with("not_assessed").iter().map(|i| &i["rule"]).collect();
    let hints: Vec<&Value> = doc["hints"].as_array().into_iter().flatten().collect();
    if present.is_empty() && unchecked.is_empty() && hints.is_empty() {
        return None;
    }
    let items: Vec<Value> = present
        .iter()
        .take(STATUS_TOP)
        .map(|i| {
            let mut codes: Vec<&str> = Vec::new();
            for c in i["rel"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                if !codes.contains(&c) {
                    codes.push(c);
                }
            }
            let mut m = Map::new();
            m.insert("rule".into(), i["rule"].clone());
            m.insert(
                "rel".into(),
                json!(codes.iter().take(STATUS_REL).copied().collect::<Vec<_>>().join(" ")),
            );
            if codes.len() > STATUS_REL {
                m.insert("rel_total".into(), json!(codes.len()));
            }
            Value::Object(m)
        })
        .collect();
    let mut m = Map::new();
    // the scalars named for the section, so the text form does not read them as fields of the status
    if present.len() > items.len() {
        m.insert("pattern_total".into(), json!(present.len()));
    }
    let hash = doc["family_hash"].as_str().unwrap_or_default();
    let short: String = hash
        .trim_start_matches("sha256:")
        .chars()
        .take(STATUS_HASH_HEX)
        .collect();
    m.insert("family_hash12".into(), json!(short));
    if !items.is_empty() {
        m.insert("items".into(), Value::Array(items));
    }
    if !unchecked.is_empty() {
        m.insert("not_assessed".into(), json!(unchecked));
    }
    if hints.len() > STATUS_HINTS {
        m.insert("hint_total".into(), json!(hints.len()));
    }
    if !hints.is_empty() {
        let short: Vec<Value> = hints
            .iter()
            .take(STATUS_HINTS)
            .map(|h| {
                let mut s = Map::new();
                for k in ["rule", "rel", "gene", "withheld"] {
                    if let Some(v) = h.get(k) {
                        s.insert(k.into(), v.clone());
                    }
                }
                Value::Object(s)
            })
            .collect();
        m.insert("hints".into(), Value::Array(short));
    }
    Some(Value::Object(m))
}

// ---------------------------------------------------------------- hints ----
//
// Cross-profile hints (`data/family/hints.yaml`): a result in a relative's own profile that a cited
// source links to a test in this profile's person, such as LDL-C of 190 mg/dL or more in a mother. A
// hint fires only on a consented pair (table `family_share`: the source shares the rule's category
// with this profile) whose relative row here is linked to the source profile. It names the rule, the
// relationship code and the analyte or gene, never the source, the value or its src ids.

const HINTS_FILE: &str = "hints.yaml";
const HINTS_SHIPPED: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../data/family/hints.yaml"));
/// What a source can share (`family_share.categories`).
pub const SHARE_CATEGORIES: [&str; 2] = ["labs", "cascade"];
/// How many hints the `family` section of get_health_status lists; `hint_total` counts them all.
pub const STATUS_HINTS: usize = 3;

/// What a hint rule looks for in the source's own record.
#[derive(Debug, Clone)]
pub enum HintTest {
    /// A current observation of `analyte` (an alias group) at or above `at_least` in `unit`, the
    /// group's canonical unit.
    Lab {
        analyte: String,
        at_least: f64,
        unit: String,
    },
    /// A current genome finding in one of these categories; an unconfirmed call never counts.
    Finding { categories: Vec<String> },
}

#[derive(Debug, Clone)]
pub struct HintRule {
    pub id: String,
    /// The share category it needs: `labs` or `cascade`.
    pub category: String,
    pub source: String,
    pub basis: String,
    pub cite: String,
    pub degree: Vec<i32>,
    /// A minor target gets it, shown only to the target's guardians.
    pub minors: bool,
    pub test: HintTest,
}

#[derive(Debug, Clone)]
pub struct HintRules {
    pub version: String,
    pub rules: Vec<HintRule>,
    pub templates: Value,
}

fn hint_err(what: impl std::fmt::Display) -> CitedError {
    CitedError(format!("{HINTS_FILE}: {what}"))
}

/// Check one hints file.
pub fn parse_hints(bytes: &[u8]) -> std::result::Result<HintRules, CitedError> {
    let file = cited::load_bytes(std::path::Path::new(HINTS_FILE), bytes)?;
    let templates = file.doc.get("templates").cloned().unwrap_or(Value::Null);
    let mut seen = BTreeSet::new();
    let mut rules = Vec::new();
    for row in &file.rows {
        let id = row
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| hint_err("a row has no id"))?
            .to_string();
        if !seen.insert(id.clone()) {
            return Err(hint_err(format!("{id} appears twice")));
        }
        let at = |what: &str| hint_err(format!("{id}: {what}"));
        let field = |k: &str| {
            row.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .ok_or_else(|| at(&format!("no {k}")))
        };
        let category = field("category")?;
        if !SHARE_CATEGORIES.contains(&category.as_str()) {
            return Err(at(&format!("unknown category {category}")));
        }
        let basis = field("basis")?;
        if !BASES.contains(&basis.as_str()) {
            return Err(at(&format!("unknown basis {basis}")));
        }
        let degree: Vec<i32> = row
            .get("degree")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .ok_or_else(|| at("degree is a list of 1, 2 or 3"))?
            .iter()
            .map(|d| {
                d.as_i64()
                    .and_then(|d| i32::try_from(d).ok())
                    .filter(|d| (1..=3).contains(d))
                    .ok_or_else(|| at("degree is a list of 1, 2 or 3"))
            })
            .collect::<std::result::Result<_, _>>()?;
        let minors = row
            .get("minors")
            .and_then(Value::as_bool)
            .ok_or_else(|| at("minors is true or false"))?;
        let test = if category == "labs" {
            if row.contains_key("findings") {
                return Err(at("a labs rule reads no findings"));
            }
            HintTest::Lab {
                analyte: field("analyte")?,
                at_least: row
                    .get("at_least")
                    .and_then(Value::as_f64)
                    .filter(|v| *v > 0.0)
                    .ok_or_else(|| at("at_least is a positive number"))?,
                unit: field("unit")?,
            }
        } else {
            if row.contains_key("analyte") {
                return Err(at("a cascade rule reads no analyte"));
            }
            // a genetic finding never reaches a minor
            if minors {
                return Err(at("a cascade rule is for adults only (minors: false)"));
            }
            let categories = strings(row.get("findings"))
                .filter(|c| !c.is_empty())
                .ok_or_else(|| at("findings is a list of genome categories"))?;
            if let Some(c) = categories
                .iter()
                .find(|c| !ownhealth_genome::CATEGORIES.contains(&c.as_str()))
            {
                return Err(at(&format!("unknown finding category {c}")));
            }
            HintTest::Finding { categories }
        };
        let mut parts = vec![id.clone()];
        if category == "cascade" {
            parts.push("withheld".into());
        }
        for key in &parts {
            for part in ["title", "why"] {
                if templates.get(part).and_then(|t| t.get(key)).is_none() {
                    return Err(hint_err(format!("{key}: no {part} template")));
                }
            }
        }
        rules.push(HintRule {
            source: field("source")?,
            cite: field("cite")?,
            id,
            category,
            basis,
            degree,
            minors,
            test,
        });
    }
    Ok(HintRules {
        version: file.version,
        rules,
        templates,
    })
}

/// The shipped hints file, read once.
pub fn load_hints() -> Result<&'static HintRules> {
    static LOADED: OnceLock<std::result::Result<HintRules, String>> = OnceLock::new();
    LOADED
        .get_or_init(|| parse_hints(HINTS_SHIPPED.as_bytes()).map_err(|e| e.0))
        .as_ref()
        .map_err(|e| ownhealth_core::Error::Other(anyhow::anyhow!("family hints: {e}")))
}

/// One consented source as this profile's relative row sees it.
#[derive(Debug, Clone, Default)]
pub struct HintSource {
    /// The RoleCode of this profile's relative row linked to the source profile.
    pub rel: String,
    /// What the source shares with this profile.
    pub categories: Vec<String>,
    /// A minor is never a source.
    pub minor: bool,
    /// The lab rules whose test the source's results meet.
    pub labs: BTreeSet<String>,
    /// Per cascade rule, the genes of the source's findings, each with whether it is sensitive.
    pub findings: BTreeMap<String, Vec<(String, bool)>>,
}

/// What the caller may see of this profile's hints.
#[derive(Debug, Clone, Default)]
pub struct HintViewer {
    /// read:records and read:labs here.
    pub labs: bool,
    /// read:genome here.
    pub genome: bool,
    /// The genome gate here opens sensitive genes (read:sensitive and this profile's switch).
    pub sensitive: bool,
    /// This profile's person is a minor.
    pub target_minor: bool,
    /// The caller is this profile's guardian.
    pub guardian: bool,
}

/// The hints of one profile, in rule order, then drawing order, then gene. Pure, so the consent and
/// gate matrix can be checked without a database.
pub fn hint_items(rules: &HintRules, cat: &Catalog, viewer: &HintViewer, sources: &[HintSource]) -> Vec<Value> {
    // (rule index, generation, slot, rel, gene or analyte, withheld) for order and dedupe
    let mut found: BTreeSet<(usize, i32, i32, String, String, bool)> = BTreeSet::new();
    for s in sources.iter().filter(|s| !s.minor) {
        let Some(row) = cat.relationship(&s.rel).filter(|r| r.degree > 0) else {
            continue;
        };
        for (i, rule) in rules.rules.iter().enumerate() {
            if !s.categories.contains(&rule.category) || !rule.degree.contains(&row.degree) {
                continue;
            }
            if viewer.target_minor && !(rule.minors && viewer.guardian) {
                continue;
            }
            let mut add = |what: &str, withheld: bool| {
                found.insert((i, row.generation, row.slot, s.rel.clone(), what.into(), withheld))
            };
            match &rule.test {
                HintTest::Lab { analyte, .. } => {
                    if viewer.labs && s.labs.contains(&rule.id) {
                        add(analyte, false);
                    }
                }
                HintTest::Finding { .. } => {
                    if !viewer.genome {
                        continue;
                    }
                    for (gene, sensitive) in s.findings.get(&rule.id).into_iter().flatten() {
                        if *sensitive && !viewer.sensitive {
                            add("", true);
                        } else {
                            add(gene, false);
                        }
                    }
                }
            }
        }
    }
    found
        .into_iter()
        .map(|(i, _, _, rel, what, withheld)| {
            let rule = &rules.rules[i];
            let mut m = Map::new();
            m.insert("rule".into(), json!(rule.id));
            m.insert("category".into(), json!(rule.category));
            m.insert("rel".into(), json!(rel));
            match (&rule.test, withheld) {
                (HintTest::Lab { .. }, _) => {
                    m.insert("analyte".into(), json!(what));
                }
                (HintTest::Finding { .. }, true) => {
                    m.insert("withheld".into(), json!(true));
                }
                (HintTest::Finding { .. }, false) => {
                    m.insert("gene".into(), json!(what));
                }
            }
            m.insert("basis".into(), json!(rule.basis));
            m.insert("source".into(), json!(rule.source));
            m.insert("cite".into(), json!(rule.cite));
            Value::Object(m)
        })
        .collect()
}

/// The document with its hints: `hints` only when there is one, so a profile without any keeps the
/// `family_hash` it had before hints existed, and a revoke brings that hash back.
pub fn with_hints(doc: Value, hints: Vec<Value>) -> Result<Value> {
    if hints.is_empty() {
        return Ok(doc);
    }
    let mut doc = doc;
    if let Some(m) = doc.as_object_mut() {
        m.shift_remove("family_hash");
        m.insert("hints".into(), Value::Array(hints));
    }
    let hash = family_hash(&doc)?;
    if let Some(m) = doc.as_object_mut() {
        m.insert("family_hash".into(), json!(hash));
    }
    Ok(doc)
}

/// The consented sources of one profile with what each may feed, read as of `as_of`. The source's
/// results are read only for the categories it shares, and never for a minor source.
pub async fn hint_sources(
    conn: &mut PgConnection,
    rules: &HintRules,
    target: &ownhealth_core::access::Profile,
    read_sensitive: bool,
    as_of: NaiveDate,
) -> Result<Vec<HintSource>> {
    Ok(
        load_hint_sources(conn, rules, target, read_sensitive, as_of, day_end(as_of), None)
            .await?
            .into_iter()
            .map(|(_, source)| source)
            .collect(),
    )
}

async fn load_hint_sources(
    conn: &mut PgConnection,
    rules: &HintRules,
    target: &ownhealth_core::access::Profile,
    read_sensitive: bool,
    as_of: NaiveDate,
    cutoff: DateTime<Utc>,
    visible_members: Option<&[Uuid]>,
) -> Result<Vec<(Uuid, HintSource)>> {
    let sql = format!(
        "select m.id, s.source_profile_id, s.categories, m.relationship from family_share s \
         join family_member_link l on l.linked_profile_id = s.source_profile_id \
         join family_member m on m.id = l.family_member_id \
         join family_member_access access on access.id = m.id \
         where s.target_profile_id = $1 and m.profile_id = $1 and ($3 or not access.sensitive) and {} \
         and ($4::uuid[] is null or (m.id = any($4) and s.granted_at <= $2)) \
         order by m.relationship, s.source_profile_id",
        ownhealth_core::lifecycle::visible_sql("m", "$2")
    );
    let shares: Vec<(Uuid, Uuid, Vec<String>, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(target.id)
        .bind(cutoff)
        .bind(read_sensitive)
        .bind(visible_members)
        .fetch_all(&mut *conn)
        .await?;
    let mut out = Vec::new();
    for (member_id, source_id, categories, rel) in shares {
        let Some(source) = ownhealth_core::access::get_profile(&mut *conn, source_id).await? else {
            continue;
        };
        let aom = ownhealth_core::access::majority(&mut *conn, source.household_id).await?;
        let mut s = HintSource {
            rel,
            minor: source.is_minor(as_of, aom),
            categories,
            ..HintSource::default()
        };
        if s.minor {
            out.push((member_id, s));
            continue;
        }
        for rule in rules.rules.iter().filter(|r| s.categories.contains(&r.category)) {
            match &rule.test {
                HintTest::Lab {
                    analyte,
                    at_least,
                    unit,
                } => {
                    let sql = format!(
                        "select exists (select 1 from observation o where o.profile_id = $1 \
                         and o.alias_group = $2 and o.unit_canonical = $3 and o.value_canonical >= $4 \
                         and (o.value_cmp is null or o.value_cmp in ('>', '>=')) and o.sensitivity = '{{}}' and {})",
                        ownhealth_core::lifecycle::visible_sql("o", "$5")
                    );
                    let hit: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                        .bind(source_id)
                        .bind(analyte)
                        .bind(unit)
                        .bind(at_least)
                        .bind(cutoff)
                        .fetch_one(&mut *conn)
                        .await?;
                    if hit {
                        s.labs.insert(rule.id.clone());
                    }
                }
                HintTest::Finding { categories } => {
                    // a carried variant only, as the couple view counts one (ownhealth-genome couple.rs
                    // `is_present`): an `alt` call (or none) that no confirmation test refuted
                    let sql = format!(
                        "select distinct f.gene, f.sensitive from genome_finding f \
                         join genome_dataset d on d.id = f.dataset_id where f.profile_id = $1 \
                         and d.status <> 'retracted' and f.category = any($2) and f.confidence <> 'unconfirmed' \
                         and (f.call_state is null or f.call_state = 'alt') and f.verification_status <> 'refuted' \
                         and f.gene is not null and {} order by f.gene",
                        ownhealth_core::lifecycle::visible_sql("f", "$3")
                    );
                    let rows: Vec<(String, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
                        .bind(source_id)
                        .bind(categories)
                        .bind(cutoff)
                        .fetch_all(&mut *conn)
                        .await?;
                    let mut genes: BTreeMap<String, bool> = BTreeMap::new();
                    for (gene, sensitive) in rows {
                        let sensitive = sensitive || ownhealth_genome::is_sensitive_gene(&gene);
                        *genes.entry(gene).or_default() |= sensitive;
                    }
                    if !genes.is_empty() {
                        s.findings.insert(rule.id.clone(), genes.into_iter().collect());
                    }
                }
            }
        }
        out.push((member_id, s));
    }
    Ok(out)
}

/// The hints of one profile for one caller: the caller's permission there (the one the caller
/// checked, so every check reads one snapshot of it), the genome gate of this profile for the
/// caller's surface (a token is an agent), and the minor rule.
pub async fn hints(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &Permission,
    as_of: NaiveDate,
) -> Result<Vec<Value>> {
    if !perm.read_scopes().contains("read:records") {
        return Ok(Vec::new());
    }
    let viewer = hint_viewer(&mut *conn, principal, perm, as_of).await?;
    let rules = load_hints()?;
    let sources = hint_sources(
        conn,
        rules,
        &perm.profile,
        perm.may_read_sensitive("read:records"),
        as_of,
    )
    .await?;
    Ok(hint_items(rules, ownhealth_core::family::catalog()?, &viewer, &sources))
}

/// The rendered hints for a paged read, with the relative that granted the consent through its
/// linked profile. Consent must still be present when the page is requested.
pub async fn hints_at(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &Permission,
    cutoff: DateTime<Utc>,
    visible_members: &[Uuid],
) -> Result<Vec<(Uuid, Value)>> {
    if visible_members.is_empty() || !perm.read_scopes().contains("read:records") {
        return Ok(Vec::new());
    }
    let as_of = cutoff.date_naive();
    let viewer = hint_viewer(&mut *conn, principal, perm, as_of).await?;
    let rules = load_hints()?;
    let catalog = ownhealth_core::family::catalog()?;
    let sources = load_hint_sources(
        conn,
        rules,
        &perm.profile,
        perm.may_read_sensitive("read:records"),
        as_of,
        cutoff,
        Some(visible_members),
    )
    .await?;
    let mut hints = Vec::new();
    for (member_id, source) in sources {
        for hint in hint_items(rules, catalog, &viewer, &[source]) {
            hints.push((member_id, render_hint(rules, &hint)));
        }
    }
    Ok(hints)
}

async fn hint_viewer(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &Permission,
    as_of: NaiveDate,
) -> Result<HintViewer> {
    let target = &perm.profile;
    let aom = ownhealth_core::access::majority(&mut *conn, target.household_id).await?;
    let surface = if principal.kind == ownhealth_core::access::PrincipalKind::Token {
        "agents"
    } else {
        "ui"
    };
    let gate = ownhealth_genome::gate_for(perm, surface, as_of, aom)?;
    Ok(HintViewer {
        labs: perm.has("read:labs"),
        genome: perm.has("read:genome"),
        sensitive: gate.sensitive,
        target_minor: target.is_minor(as_of, aom),
        guardian: perm.role == "guardian",
    })
}

/// The words of one hint: `title` and `why` as `{en, es}`, with the gene in the title. A withheld gene
/// reads as a shared genetic finding, with no gene.
fn render_hint(rules: &HintRules, h: &Value) -> Value {
    let key = if h["withheld"] == true {
        "withheld"
    } else {
        h["rule"].as_str().unwrap_or_default()
    };
    let gene = h["gene"].as_str().unwrap_or_default();
    let t = |part: &str| {
        let v = rules.templates.get(part).and_then(|p| p.get(key));
        let fill = |lang: &str| {
            v.and_then(|v| v.get(lang))
                .and_then(Value::as_str)
                .map(|s| s.replace("{gene}", gene))
        };
        ownhealth_core::langs::per_lang(|l| json!(fill(l)))
    };
    let mut m = h.as_object().cloned().unwrap_or_default();
    m.insert("title".into(), t("title"));
    m.insert("why".into(), t("why"));
    Value::Object(m)
}

#[cfg(test)]
mod shared_history_tests {
    use super::*;
    use ownhealth_core::family::{self, MemberIn, ancestors};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_core::testing::TestDb;

    /// The profile grant lookup of a relatives read does not grow with the relatives. The scan
    /// counters count scans in the plan, not statements: a nested loop over `profile_grant` reports
    /// one scan per outer row from a single query. So the guard compares the count for 4 relatives
    /// with the count for 8, under the same statistics, instead of asserting one fixed number.
    #[tokio::test]
    async fn shared_relatives_use_one_profile_grant_lookup() -> anyhow::Result<()> {
        let db = TestDb::new().await?;
        let mut conn = db.pool.acquire().await?;
        let mut readers = Vec::new();
        for count in [4, 8] {
            let household =
                ownhealth_core::demo::create_rivera_family(&mut conn, &format!("Synthetic family grants {count}"))
                    .await?;
            let alex = household.profile("alex");
            let actor = household.user("alex");
            let src = SrcRef::New(SrcIn::manual(Some(actor)));
            let mut member = MemberIn::new(alex, "GGRFTH");
            member.deceased = true;
            for _ in 0..count {
                ancestors::create(&mut conn, &member, &src, "person", Some(actor)).await?;
            }
            readers.push((count, Principal::session(actor, household.household_id), alex));
        }
        // Fresh statistics now, so autoanalyze has no reason to change the plan between the two reads.
        sqlx::query("analyze").execute(&mut *conn).await?;
        drop(conn);

        let day = ownhealth_core::access::today_utc().succ_opt().expect("next day");
        let mut scans = Vec::new();
        for (count, principal, alex) in readers {
            // Each read in its own transaction: the counters cover that read only.
            let mut tx = db.pool.begin().await?;
            let rows = relatives(&mut tx, &principal, alex, true, day, LinkedAccess::Ordinary).await?;
            assert_eq!(rows.len(), count);
            let grant_scans: i64 = sqlx::query_scalar(
                "select seq_scan + idx_scan from pg_stat_xact_user_tables where relid = 'profile_grant'::regclass",
            )
            .fetch_one(&mut *tx)
            .await?;
            tx.rollback().await?;
            scans.push(grant_scans);
        }
        assert_eq!(
            scans[0], scans[1],
            "profile_grant scans with 4 relatives vs 8: the lookup must not run per relative"
        );
        Ok(())
    }

    /// A shared relative's sensitivity only grows: a later correction cannot clear it, and a
    /// correction that adds it hides the relative from reports read without read:sensitive.
    #[tokio::test]
    async fn report_sensitivity_follows_the_shared_relative_and_never_shrinks() -> anyhow::Result<()> {
        let db = TestDb::new().await?;
        let mut conn = db.pool.acquire().await?;
        let household = ownhealth_core::demo::create_rivera_family(&mut conn, "Fenreach report fixture").await?;
        let alex = household.profile("alex");
        let sam = household.profile("sam");
        let actor = household.user("sam");
        let owner = Principal::session(household.user("alex"), household.household_id);
        let day = ownhealth_core::access::today_utc().succ_opt().expect("next day");
        let src = SrcRef::New(SrcIn::manual(Some(actor)));

        // Sensitive from the start: the report without read:sensitive leaves it out.
        let mut member = MemberIn::new(sam, "GGRFTH");
        member.deceased = true;
        member.sensitivity.push("mental_health".into());
        let added = ancestors::create(&mut conn, &member, &src, "person", Some(actor)).await?;
        let shared = family::get(&mut conn, added.id).await?.expect("shared relative");
        ancestors::link_descendant(&mut conn, &shared, alex, "GGRFTH", true, actor, &src).await?;
        let link = family::list(&mut conn, alex, true)
            .await?
            .into_iter()
            .find(|row| row.ancestor_id == shared.ancestor_id)
            .expect("Alex's descendant link");
        let report = relatives(&mut conn, &owner, alex, false, day, LinkedAccess::Ordinary).await?;
        assert!(report.iter().all(|row| row.id != link.id));
        let authorized = relatives(&mut conn, &owner, alex, true, day, LinkedAccess::Ordinary).await?;
        assert!(authorized.iter().any(|row| row.id == link.id));
        member.sensitivity.clear();
        let shared = family::get(&mut conn, added.id).await?.expect("shared relative");
        let cleared = ancestors::correct(&mut conn, &shared, &member, actor).await;
        assert!(matches!(cleared, Err(ownhealth_core::Error::Invalid(_))), "{cleared:?}");

        // Plain at first, sensitive after a correction: the report follows the current facts.
        let mut plain = MemberIn::new(sam, "GGRMTH");
        plain.deceased = true;
        let added = ancestors::create(&mut conn, &plain, &src, "person", Some(actor)).await?;
        let shared = family::get(&mut conn, added.id).await?.expect("shared relative");
        ancestors::link_descendant(&mut conn, &shared, alex, "GGRMTH", true, actor, &src).await?;
        let link = family::list(&mut conn, alex, true)
            .await?
            .into_iter()
            .find(|row| row.ancestor_id == shared.ancestor_id)
            .expect("Alex's descendant link");
        let report = relatives(&mut conn, &owner, alex, false, day, LinkedAccess::Ordinary).await?;
        assert!(report.iter().any(|row| row.id == link.id));
        plain.sensitivity.push("mental_health".into());
        ancestors::correct(&mut conn, &shared, &plain, actor).await?;
        let report = relatives(&mut conn, &owner, alex, false, day, LinkedAccess::Ordinary).await?;
        assert!(report.iter().all(|row| row.id != link.id));
        let authorized = relatives(&mut conn, &owner, alex, true, day, LinkedAccess::Ordinary).await?;
        assert!(authorized.iter().any(|row| row.id == link.id));
        Ok(())
    }

    /// A pattern cites the single shared revision that supplied all of its contributing facts,
    /// omits any citation when creation and correction sources are mixed, and never cites a
    /// revision from another profile or the source of a descendant link.
    #[tokio::test]
    async fn a_pattern_cites_a_single_shared_revision_and_omits_mixed_sources() -> anyhow::Result<()> {
        let db = TestDb::new().await?;
        let mut conn = db.pool.acquire().await?;
        let household = ownhealth_core::demo::create_rivera_family(&mut conn, "Synthetic revision citations").await?;
        let alex = household.profile("alex");
        let sam = household.profile("sam");
        let actor = household.user("sam");
        let sam_reader = Principal::session(actor, household.household_id);
        let alex_reader = Principal::session(household.user("alex"), household.household_id);
        let day = ownhealth_core::access::today_utc().succ_opt().expect("next day");
        let mut member = MemberIn::new(sam, "MGRMTH");
        member.deceased = true;
        let src = SrcRef::New(SrcIn::manual(Some(actor)));
        let added = ancestors::create(&mut conn, &member, &src, "person", Some(actor)).await?;
        let shared = family::get(&mut conn, added.id).await?.expect("shared relative");
        ancestors::link_descendant(&mut conn, &shared, alex, "MGRMTH", false, actor, &src).await?;
        // the history before any correction, for the read at that version below
        let before_correction = family::shared::capture(&mut conn, household.household_id).await?;

        // Mixed sources: creation (source A) still supplies sex_at_birth while a condition-only
        // correction (source B) supplies cancer_ovary -> no single source to cite.
        member.conditions.push(family::FamilyCondition {
            kind: "cancer_ovary".into(),
            ..family::FamilyCondition::default()
        });
        let mixed_change_set = ancestors::correct(&mut conn, &shared, &member, actor).await?;
        let mixed_src: String =
            sqlx::query_scalar("select distinct src_id from family_authored_change where change_set = $1")
                .bind(mixed_change_set)
                .fetch_one(&mut *conn)
                .await?;
        assert_ne!(mixed_src, shared.src_id);

        let of = |rows: Vec<Relative>, id: Uuid| rows.into_iter().find(|row| row.id == id).expect("relative");
        let mixed_on_sam = of(
            relatives(&mut conn, &sam_reader, sam, true, day, LinkedAccess::Ordinary).await?,
            shared.id,
        );
        assert_eq!(mixed_on_sam.conditions.len(), 1);
        assert_eq!(
            mixed_on_sam.src, None,
            "mixed creation and correction sources omit a single citation"
        );

        // Single revision source: re-authoring both sex_at_birth and the condition in one
        // correction leaves a single contributing source, which Sam cites and Alex does not.
        let shared = family::get(&mut conn, added.id).await?.expect("shared relative");
        member.sex_at_birth = Some("unknown".into());
        member.conditions[0].onset_age = Some(55);
        let change_set = ancestors::correct(&mut conn, &shared, &member, actor).await?;
        let revision_src: String =
            sqlx::query_scalar("select distinct src_id from family_authored_change where change_set = $1")
                .bind(change_set)
                .fetch_one(&mut *conn)
                .await?;
        assert_ne!(revision_src, shared.src_id);
        assert_ne!(revision_src, mixed_src);

        let on_sam = of(
            relatives(&mut conn, &sam_reader, sam, true, day, LinkedAccess::Ordinary).await?,
            shared.id,
        );
        assert_eq!(on_sam.conditions.len(), 1);
        assert_eq!(on_sam.src.as_deref(), Some(revision_src.as_str()));
        let link = family::list(&mut conn, alex, true)
            .await?
            .into_iter()
            .find(|row| row.ancestor_id == shared.ancestor_id)
            .expect("Alex's descendant link");
        let on_alex = of(
            relatives(&mut conn, &alex_reader, alex, true, day, LinkedAccess::Ordinary).await?,
            link.id,
        );
        assert_eq!(on_alex.conditions.len(), 1);
        assert_eq!(on_alex.src, None, "a revision from another profile is not cited there");

        // At the history version before the correction the condition is absent, and the relative
        // cites its link: the person who created it wrote no authored change with a source.
        let sam_perm = effective_permission(&mut conn, &sam_reader, sam).await?.own_only();
        let before = family_gate::relative(&mut conn, &sam_perm, shared.id, before_correction)
            .await?
            .expect("the relative at the earlier version");
        assert!(before.conditions.is_empty());
        assert_eq!(before.citation(), Some(shared.src_id.as_str()));
        Ok(())
    }
}
