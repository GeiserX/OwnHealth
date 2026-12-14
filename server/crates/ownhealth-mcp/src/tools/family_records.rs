//! Family history read tool (`get_family_history`) and reviewed write providers
//! (`family_member`, `family_edge`) for MCP v2 (docs/design/mcp-v2.md, lane D).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use ownhealth_core::access::{self, Permission};
use ownhealth_core::family::ancestors;
use ownhealth_core::family::gate as relatives;
use ownhealth_core::family::{self, EdgeIn, FamilyCondition, FamilyEdge, LinkChange, Member, MemberIn};
use ownhealth_core::provenance::{SrcIn, SrcRef, create_src};
use ownhealth_core::review::{ChangeDraft, ChangeOp, McpChange};
use ownhealth_core::text::untrusted;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::change::{AppliedChange, ChangeContext, ChangeDomain, PreparedChange, ReviewContext};
use super::{Answer, Call, Keyset, ToolResult, ToolSpec, observations::doc_handle, records, source};
use crate::envelope::ToolError;
use crate::gate::{self, Withheld};
use crate::v2_contract as v2;

pub static SPEC: ToolSpec = ToolSpec {
    name: "get_family_history",
    title: "Family history",
    description: "Read a profile's family history: relatives, parent-link pedigree edges, or derived \
clinical family patterns. Use staged_evidence to find files you uploaded for an ancestor. Sensitive branches and evidence \
are visible only with read:sensitive.",
    input_schema,
    any_scope: &["read:records"],
    all_scopes: &[],
    profile_bound: true,
    read_only: true,
};

fn input_schema() -> Value {
    let mut properties = v2::collection_properties();
    properties.extend([
        ("profile".into(), v2::id_schema()),
        (
            "view".into(),
            json!({"enum": ["members", "pedigree", "patterns", "staged_evidence"], "default": "members"}),
        ),
        ("id".into(), v2::id_schema()),
        (
            "depth".into(),
            json!({"type": "integer", "minimum": 1, "maximum": 8, "default": 4}),
        ),
    ]);
    json!({
        "type": "object",
        "required": ["profile"],
        "properties": properties,
        "additionalProperties": false,
    })
}

pub fn data_schema() -> Value {
    json!({
        "type": "object",
        "required": ["view", "items"],
        "properties": {
            "view": {"enum": ["members", "pedigree", "patterns", "staged_evidence"]},
            "items": {
                "type": "array",
                "items": {"type": "object"},
            },
        },
        "additionalProperties": false,
    })
}

pub fn register() {
    super::change::register_domain(&MEMBER_DOMAIN);
    super::change::register_domain(&EDGE_DOMAIN);
}

fn unknown_relative() -> ToolError {
    ToolError::fix(
        "unknown",
        "This relative is unavailable.",
        "Use a relative ID from get_family_history.",
    )
}

fn unknown_record() -> ToolError {
    ToolError::fix(
        "unknown",
        "This record or source is unavailable.",
        "Use a record or source this token can read.",
    )
}

#[derive(sqlx::FromRow)]
struct VisibleMemberRow {
    #[sqlx(flatten)]
    member: Member,
    src_kind: String,
}

/// Where a call reads shared relatives' facts: at the history it captured (or its cursor carries),
/// else at its explicit `as_of`.
fn shared_cutoff(call: &Call<'_>) -> family::Cutoff {
    call.family_history
        .map_or_else(|| call.as_of.at_utc().into(), family::Cutoff::History)
}

/// Where a relative sorts in the members view: its depth, then a tie-break. Every relative's depth
/// is the generation its relationship gives (#328 review round 5: one definition for local and
/// shared relatives). The tie-break is a local relative's `handle`, and a shared relative's link
/// (the profile's one endpoint of the ancestor), which a relink keeps under a new row (#305 review
/// round 5). Neither part reads the pedigree edges: the page cursor pins the edges at the call's
/// cutoff, but a shared relative's row at the captured history, and a relink can drop a parent edge
/// of the old row that set its pedigree depth, so a depth read from the edges could move it past a
/// cursor and show it on a later page again (round 6). The relationship cannot change across a
/// relink ([`family::ancestors::link_descendant`] refuses one with another relationship), and a
/// local relative's correction is a new row after the cutoff.
fn member_sort_key(
    secret: &str,
    principal: &access::Principal,
    cat: &family::Catalog,
    member: &Member,
    handle: &str,
) -> (i32, String) {
    let depth = cat
        .relationship(&member.relationship)
        .map_or(0, |rel| rel.generation.abs());
    match member.ancestor_id {
        Some(ancestor) => (depth, v2::record_handle(secret, principal, "family_link", ancestor)),
        None => (depth, handle.to_owned()),
    }
}

/// The relatives of `perm`'s profile at the cutoffs, their rows and their shared facts read in one
/// [`family::shared::Snapshot`] of the family history (#305 review round 5).
async fn load_member_candidates(
    conn: &mut PgConnection,
    perm: &Permission,
    cutoff: DateTime<Utc>,
    shared_at: family::Cutoff,
) -> ownhealth_core::Result<Vec<VisibleMemberRow>> {
    let mut snapshot = family::shared::Snapshot::begin(conn, &[perm.profile.household_id]).await?;
    loop {
        let rows = load_member_candidates_once(snapshot.conn(), perm, cutoff, shared_at).await?;
        if snapshot.settled().await? {
            snapshot.finish().await?;
            return Ok(rows);
        }
    }
}

async fn load_member_candidates_once(
    conn: &mut PgConnection,
    perm: &Permission,
    cutoff: DateTime<Utc>,
    shared_at: family::Cutoff,
) -> ownhealth_core::Result<Vec<VisibleMemberRow>> {
    let include_sensitive = perm.may_read_sensitive("read:records");
    // a shared endpoint belongs to the captured history by its version, not by the transaction's
    // start time: a link committed after the call began but before the capture is part of the
    // captured history (#305 review round 4); a local row keeps the timestamp cutoff
    let version = match shared_at {
        family::Cutoff::History(h) => Some(h.version),
        _ => None,
    };
    let candidates = sqlx::query_as::<_, VisibleMemberRow>(sqlx::AssertSqlSafe(format!(
        "select {}, s.kind as src_kind
         from family_member m \
         join family_member_access visible on visible.id = m.id
         join src s on s.id = m.src_id \
         left join family_member_link l on l.family_member_id = m.id \
         where m.profile_id = $1 \
           and (case when m.ancestor_id is not null and $4::bigint is not null then m.linked_in <= $4 \
                     else m.recorded_at <= $2 end) \
           and (m.status = 'current' or (m.status in ('superseded', 'retracted') and m.superseded_at > $2)) \
           and (m.ancestor_id is null or m.status = 'current')
           and ($3 or not visible.sensitive) \
         order by m.recorded_at, m.id",
        family::MEMBER_COLUMNS,
    )))
    .bind(perm.profile.id)
    .bind(cutoff)
    .bind(include_sensitive)
    .bind(version)
    .fetch_all(&mut *conn)
    .await?;
    let mut visible = Vec::with_capacity(candidates.len());
    for mut candidate in candidates {
        // The first query's sensitivity may predate a revision written since: the gate fills the
        // facts at the cutoff and checks their sensitivity now and then, and the link's history.
        if relatives::fill(conn, perm, &mut candidate.member, shared_at).await? {
            if let Some(source) = candidate.member.citation().filter(|id| *id != candidate.member.src_id) {
                candidate.src_kind = sqlx::query_scalar("select kind from src where id = $1")
                    .bind(source)
                    .fetch_one(&mut *conn)
                    .await?;
            }
            visible.push(candidate);
        }
    }
    Ok(visible)
}

/// The edges of `perm`'s profile at `cutoff` between relatives the read shows (`visible`, each with
/// its shared ancestor). An edge that a later relink moved off an older version of a shared link
/// keeps its place: its endpoint reads as the link the read shows for the same ancestor, the stable
/// identity of a shared relative on a profile, so a resumed cursor never loses it (#328 review round
/// 14). An endpoint the read does not show, and no link stands for, drops the edge.
async fn load_edge_candidates(
    conn: &mut PgConnection,
    perm: &Permission,
    cutoff: DateTime<Utc>,
    visible: &BTreeMap<Uuid, Option<Uuid>>,
) -> ownhealth_core::Result<Vec<FamilyEdge>> {
    let profile_id = perm.profile.id;
    let rows: Vec<FamilyEdge> = sqlx::query_as(
        "select id, profile_id, from_member_id, to_member_id, relationship, src_id, status, \
         status_reason, supersedes, accepted_by, recorded_at \
         from family_edge \
         where profile_id = $1 and recorded_at <= $2 \
           and (status = 'current' or (status in ('superseded', 'retracted') and superseded_at > $2)) \
         order by recorded_at, id",
    )
    .bind(profile_id)
    .bind(cutoff)
    .fetch_all(&mut *conn)
    .await?;
    let links: HashMap<Uuid, Uuid> = visible
        .iter()
        .filter_map(|(member, ancestor)| ancestor.map(|a| (a, *member)))
        .collect();
    let mut standing_for: HashMap<Uuid, Option<Uuid>> = HashMap::new();
    let mut out = Vec::with_capacity(rows.len());
    for mut edge in rows {
        let mut ends = vec![edge.from_member_id];
        ends.extend(edge.to_member_id);
        let mut shown = Vec::with_capacity(ends.len());
        for id in ends {
            if visible.contains_key(&id) {
                shown.push(Some(id));
                continue;
            }
            let link = match standing_for.get(&id) {
                Some(link) => *link,
                None => {
                    let link = match relatives::ancestor_of(&mut *conn, perm, id).await? {
                        Some(ancestor) => links.get(&ancestor).copied(),
                        None => None,
                    };
                    standing_for.insert(id, link);
                    link
                }
            };
            shown.push(link);
        }
        let Some(from) = shown[0] else { continue };
        let to = match (edge.to_member_id, shown.get(1)) {
            (None, _) => None,
            (Some(_), Some(Some(to))) => Some(*to),
            (Some(_), _) => continue,
        };
        edge.from_member_id = from;
        edge.to_member_id = to;
        out.push(edge);
    }
    Ok(out)
}

async fn readable_linked_handles(
    conn: &mut PgConnection,
    principal: &access::Principal,
    secret: &str,
    household_id: Uuid,
) -> ownhealth_core::Result<HashMap<Uuid, String>> {
    let profiles = access::accessible_profiles(conn, principal).await?;
    let mut map = HashMap::new();
    for perm in profiles {
        if perm.profile.household_id == household_id
            && perm.has_ordinary_grant
            && perm.own_scopes.contains("read:records")
        {
            let handle = v2::profile_handle(secret, principal, &perm);
            map.insert(perm.profile.id, handle);
        }
    }
    Ok(map)
}

fn member_version(secret: &str, principal: &access::Principal, row: &Member) -> String {
    match row.ancestor_revision {
        Some(revision) => v2::record_version(secret, principal, &format!("family_member_{}", row.id), revision),
        None => v2::record_version(secret, principal, "family_member", row.id),
    }
}

fn evidence_handle(secret: &str, principal: &access::Principal, id: Uuid) -> String {
    v2::record_handle(secret, principal, "family_ancestor_document", id)
}

fn member_view(
    row: &VisibleMemberRow,
    handle: &str,
    version: String,
    call: &Call<'_>,
    linked_handles: &HashMap<Uuid, String>,
    documents: &[(bool, family::FamilyDocument)],
) -> ToolResult<Value> {
    let mode = call.mode.as_str();
    let m = &row.member;
    let origin = source::origin_for_kind(m.citation().map(|_| row.src_kind.as_str()));
    let linked_handle = m.linked_profile_id.and_then(|id| linked_handles.get(&id));
    let masked = m.linked_profile_id.is_some() && linked_handle.is_none();

    let mut fields = Map::new();
    fields.insert("relationship".into(), json!(m.relationship));
    if let Some(sex) = &m.sex_at_birth {
        fields.insert("sex_at_birth".into(), json!(sex));
    }
    fields.insert("deceased".into(), json!(m.deceased));
    if m.ancestor_id.is_some() {
        fields.insert("shared".into(), json!(true));
    }
    // gate: labels shown, not a read
    if !m.sensitivity.is_empty() {
        fields.insert("sensitivity".into(), json!(m.sensitivity));
    }
    if !masked {
        if mode == "full" {
            if let Some(name) = &m.display_name {
                fields.insert("display_name".into(), untrusted(Some(name), origin)?);
            }
            if let Some(born) = m.born_year {
                fields.insert("born_year".into(), json!(born));
            }
            for (key, date, precision) in [
                ("born", &m.born_date, m.born_precision),
                ("death", &m.death_date, m.death_precision),
            ] {
                if let Some(date) = date {
                    fields.insert(format!("{key}_date"), json!(date));
                    fields.insert(format!("{key}_precision"), json!(precision));
                }
            }
            for (key, value) in [
                ("born_place", &m.born_place),
                ("death_place", &m.death_place),
                ("notes", &m.notes),
            ] {
                if let Some(text) = value {
                    fields.insert(key.into(), untrusted(Some(text), origin)?);
                }
            }
        }
        if let Some(age) = m.death_age {
            fields.insert("death_age".into(), json!(age));
        }
        if let Some(lh) = linked_handle {
            fields.insert("linked_profile".into(), json!(lh));
        }
        let mut conds = Vec::with_capacity(m.conditions.0.len());
        for c in &m.conditions.0 {
            let mut item = Map::from_iter([("condition_kind".into(), json!(c.kind))]);
            if let Some(detail) = &c.text {
                item.insert("detail".into(), untrusted(Some(detail), origin)?);
            }
            if let Some(age) = c.onset_age {
                item.insert("onset_age".into(), json!(age));
            }
            if c.onset_approx {
                item.insert("onset_approx".into(), json!(true));
            }
            if let Some(value) = c.contributed_to_death {
                item.insert("contributed_to_death".into(), json!(value));
            }
            if mode == "full"
                && let Some(note) = &c.source_note
            {
                item.insert("source_note".into(), untrusted(Some(note), origin)?);
            }
            conds.push(Value::Object(item));
        }
        fields.insert("conditions".into(), Value::Array(conds));
        if !documents.is_empty() {
            let mut links = Vec::new();
            for (evidence, document) in documents {
                let label_date = (mode == "full").then_some(document.collected_at).flatten();
                let id = if *evidence {
                    evidence_handle(&call.rt.settings.secret_key, call.principal, document.id)
                } else {
                    doc_handle(document.id, label_date)
                };
                let mut link = json!({"id": id});
                if mode == "full"
                    && let Some(name) = &document.filename
                {
                    link["filename"] = untrusted(Some(name), "pdf_text_layer")?;
                }
                links.push(link);
            }
            fields.insert("documents".into(), json!(links));
        }
    }

    Ok(json!({
        "id": handle,
        "version": version,
        "fields": fields,
        "src": m.citation(),
    }))
}

fn pick_lang(obj: &Value, lang: &str) -> String {
    obj.get(lang)
        .and_then(Value::as_str)
        .or_else(|| obj.get("en").and_then(Value::as_str))
        .unwrap_or_default()
        .to_string()
}

/// Drop gated provenance before any source can influence the shape of the pedigree or patterns.
/// The relatives whose sources the caller may read. A local relative is its link's source, so a
/// hidden source withholds the row. A shared relative's access comes from its visible link and its
/// sensitivity, which the family gate checked: a hidden source withholds only its citation, never
/// the row, because the endpoint's first file may have moved while another file still supports it
/// (#305 review, finding 10).
async fn gate_member_rows(
    call: &mut Call<'_>,
    mut rows: Vec<VisibleMemberRow>,
) -> ToolResult<(Vec<VisibleMemberRow>, Withheld)> {
    let perm = call.perm()?.clone();
    let policy = call.gate()?;
    let ids: Vec<String> = rows
        .iter()
        .flat_map(|row| [Some(row.member.src_id.as_str()), row.member.citation()])
        .flatten()
        .map(str::to_owned)
        .collect();
    let hidden = gate::hidden_v2_reasons(&mut *call.conn, &perm, policy, &ids, None).await?;
    let mut withheld = Withheld::default();
    rows.retain_mut(|row| {
        let m = &mut row.member;
        if m.ancestor_id.is_some() {
            if m.citation().is_some_and(|src| hidden.contains_key(src)) {
                m.restrict_citation();
            }
            return true;
        }
        let why = hidden
            .get(m.src_id.as_str())
            .or_else(|| m.citation().and_then(|src| hidden.get(src)));
        if let Some(why) = why {
            withheld.record(why);
            false
        } else {
            true
        }
    });
    Ok((rows, withheld))
}

async fn gate_family_rows<T>(
    call: &mut Call<'_>,
    mut rows: Vec<T>,
    sources: impl Fn(&T) -> (&str, Option<&str>),
) -> ToolResult<(Vec<T>, Withheld)> {
    let perm = call.perm()?.clone();
    let policy = call.gate()?;
    let ids: Vec<String> = rows
        .iter()
        .flat_map(|row| {
            let (link, revision) = sources(row);
            [Some(link), revision].into_iter().flatten().map(str::to_owned)
        })
        .collect();
    let hidden = gate::hidden_v2_reasons(&mut *call.conn, &perm, policy, &ids, None).await?;
    let mut withheld = Withheld::default();
    rows.retain(|row| {
        let (link, revision) = sources(row);
        if let Some(why) = hidden.get(link).or_else(|| revision.and_then(|src| hidden.get(src))) {
            withheld.record(why);
            false
        } else {
            true
        }
    });
    Ok((rows, withheld))
}

fn page_key(row: &Value) -> Value {
    row["_sort_key"].clone()
}

fn strip_page_keys(mut data: Map<String, Value>) -> Map<String, Value> {
    if let Some(Value::Array(items)) = data.get_mut("items") {
        for item in items.iter_mut().filter_map(Value::as_object_mut) {
            item.shift_remove("_sort_key");
        }
    }
    data
}

fn page<K: Ord + Serialize + DeserializeOwned>(
    call: &Call<'_>,
    view: &str,
    mut items: Vec<(K, Value)>,
    withheld: Withheld,
    backing: &HashMap<String, Uuid>,
) -> ToolResult<Answer> {
    if let Some(cursor) = &call.inner_cursor {
        let after = K::deserialize(cursor).map_err(|_| v2::bad_cursor())?;
        items.retain(|(key, _)| *key > after);
    }
    items.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    let limit = v2::collection_limit(&call.args);
    let more = items.len() > limit;
    items.truncate(limit);
    let items: Vec<Value> = items
        .into_iter()
        .map(|(key, mut row)| {
            row["_sort_key"] = json!(key);
            row
        })
        .collect();
    let audit = items
        .iter()
        .filter_map(|row| {
            let handle = row["id"].as_str()?;
            backing.get(handle).map(|id| (handle.to_owned(), *id))
        })
        .collect();
    let mut answer = Answer::new(Map::from_iter([
        ("view".into(), json!(view)),
        ("items".into(), json!(items)),
    ]));
    answer.pageable = Some("items");
    answer.keyset = Some(Keyset { more, key: page_key });
    answer.finalize = Some(strip_page_keys);
    answer.audit_record_handles = audit;
    answer.withheld = Some(Value::Object(withheld.as_map()));
    answer.prune = false;
    Ok(answer)
}

async fn staged_evidence(call: &mut Call<'_>, cutoff: DateTime<Utc>) -> ToolResult<Answer> {
    let perm = call.perm()?.own_only();
    let user = call.principal.user_id.ok_or_else(v2::scope_missing)?;
    if !perm.has("read:records") {
        return Err(v2::scope_missing_on(&perm, &["read:records"]).into());
    }
    let docs = ancestors::staged_documents(
        &mut *call.conn,
        perm.profile.id,
        user,
        perm.may_read_sensitive("read:records"),
        Some(cutoff),
    )
    .await?;
    let mut backing = HashMap::new();
    let mut items = Vec::with_capacity(docs.len());
    for staged in docs {
        let doc = staged.document;
        let id = evidence_handle(&call.rt.settings.secret_key, call.principal, doc.id);
        let mut item = json!({"id": id});
        if call.mode == "full"
            && let Some(name) = doc.filename
        {
            item["filename"] = untrusted(Some(&name), "person_note")?;
        }
        backing.insert(id, doc.id);
        items.push(((Reverse(staged.created_at), doc.id), item));
    }
    page(call, "staged_evidence", items, Withheld::default(), &backing)
}

pub async fn get_family_history(call: &mut Call<'_>) -> ToolResult<Answer> {
    let view = call.arg_str("view").unwrap_or("members").to_string();
    if call.args.contains_key("id") && view != "members" {
        return Err(v2::bad_input().into());
    }
    if call.args.contains_key("depth") && view != "pedigree" {
        return Err(v2::bad_input().into());
    }
    let cutoff = call.as_of.at_utc().unwrap_or_else(Utc::now);
    if view == "staged_evidence" {
        return staged_evidence(call, cutoff).await;
    }
    let depth = match call.args.get("depth") {
        Some(v) => {
            let d = v.as_i64().ok_or_else(v2::bad_input)?;
            if !(1..=8).contains(&d) {
                return Err(v2::bad_input().into());
            }
            d as i32
        }
        None => 4,
    };
    let perm = call.perm()?.clone();
    let secret = call.rt.settings.secret_key.clone();

    let shared_at = shared_cutoff(call);
    let candidates = load_member_candidates(&mut *call.conn, &perm, cutoff, shared_at).await?;
    let (rows, member_withheld) = gate_member_rows(call, candidates).await?;
    let visible_ids: BTreeMap<Uuid, Option<Uuid>> = rows.iter().map(|r| (r.member.id, r.member.ancestor_id)).collect();
    let linked_handles =
        readable_linked_handles(&mut *call.conn, call.principal, &secret, perm.profile.household_id).await?;

    let (edges, edge_withheld, placements) = if view == "patterns" {
        (Vec::new(), Withheld::default(), BTreeMap::new())
    } else {
        let candidates = load_edge_candidates(&mut *call.conn, &perm, cutoff, &visible_ids).await?;
        let (edges, withheld) = gate_family_rows(call, candidates, |edge| (&edge.src_id, None)).await?;
        let members: Vec<Member> = rows.iter().map(|r| r.member.clone()).collect();
        let placements = family::derive_placements(&members, &edges, family::catalog()?);
        (edges, withheld, placements)
    };
    let member_depth = |id: Uuid| -> i32 { placements.get(&id).map_or(0, |p| p.generation.abs()) };
    let mut backing = HashMap::new();

    match view.as_str() {
        "members" => {
            let wanted = call.arg_str("id").map(str::to_owned);
            let mut keyed = Vec::with_capacity(rows.len());
            let cat = family::catalog()?;
            for row in &rows {
                let handle = v2::record_handle(&secret, call.principal, "family_member", row.member.id);
                if wanted.as_ref().is_none_or(|wanted| wanted == &handle) {
                    let key = member_sort_key(&secret, call.principal, cat, &row.member, &handle);
                    keyed.push((key, handle, row));
                }
            }
            if wanted.is_some() && keyed.is_empty() {
                return Err(unknown_relative().into());
            }
            // Cut to the page (plus one row that tells `page` there is more) before loading files.
            if let Some(cursor) = &call.inner_cursor {
                let after = <(i32, String)>::deserialize(cursor).map_err(|_| v2::bad_cursor())?;
                keyed.retain(|(key, _, _)| *key > after);
            }
            let limit = v2::collection_limit(&call.args);
            keyed.sort_unstable_by(|(a, _, _), (b, _, _)| a.cmp(b));
            keyed.truncate(limit.saturating_add(1));
            // Load the page's files in batches: shared evidence by ancestor, profile documents by member
            // (a shared link's on the caller's own grant, as the shared relative itself does).
            let shows_documents = |linked: Option<Uuid>| linked.is_none_or(|id| linked_handles.contains_key(&id));
            let page_rows = || {
                keyed
                    .iter()
                    .take(limit)
                    .map(|(_, _, row)| *row)
                    .filter(|row| shows_documents(row.member.linked_profile_id))
            };
            let ancestor_ids: Vec<Uuid> = page_rows().filter_map(|row| row.member.ancestor_id).collect();
            let member_ids = |shared: bool| -> Vec<Uuid> {
                page_rows()
                    .filter(|row| row.member.ancestor_id.is_some() == shared)
                    .map(|row| row.member.id)
                    .collect()
            };
            let (local_ids, link_ids) = (member_ids(false), member_ids(true));
            let ancestor_docs = ancestors::documents_for(
                &mut *call.conn,
                &ancestor_ids,
                perm.may_read_sensitive("read:records"),
                Some(cutoff),
            )
            .await?;
            let own = perm.own_only();
            let mut link_docs = if own.has("read:records") {
                agent_documents_for(&mut *call.conn, &own, &link_ids).await?
            } else {
                HashMap::new()
            };
            let mut local_docs = agent_documents_for(&mut *call.conn, &perm, &local_ids).await?;
            let profile_documents = |docs: Option<Vec<family::FamilyDocument>>| {
                docs.unwrap_or_default().into_iter().map(|doc| (false, doc))
            };
            let mut items = Vec::with_capacity(keyed.len());
            for (idx, (key, handle, row)) in keyed.into_iter().enumerate() {
                let id = row.member.id;
                let version = member_version(&secret, call.principal, &row.member);
                let documents: Vec<_> = if idx < limit && shows_documents(row.member.linked_profile_id) {
                    match row.member.ancestor_id {
                        // the shared evidence, then this link's own profile documents on the caller's own grant
                        Some(ancestor) => ancestor_docs
                            .get(&ancestor)
                            .into_iter()
                            .flatten()
                            .cloned()
                            .map(|doc| (true, doc))
                            .chain(profile_documents(link_docs.remove(&id)))
                            .collect(),
                        None => profile_documents(local_docs.remove(&id)).collect(),
                    }
                } else {
                    Vec::new()
                };
                let item = member_view(row, &handle, version, call, &linked_handles, &documents)?;
                backing.insert(handle, id);
                items.push((key, item));
            }
            page(call, &view, items, member_withheld, &backing)
        }
        "pedigree" => {
            let subject_handle = v2::profile_handle(&secret, call.principal, &perm);
            let mut items = Vec::with_capacity(edges.len());
            for edge in &edges {
                let from_d = member_depth(edge.from_member_id).max(1);
                let to_d = edge.to_member_id.map_or(0, member_depth);
                if from_d > depth || to_d > depth {
                    continue;
                }
                let handle = v2::record_handle(&secret, call.principal, "family_edge", edge.id);
                let version = v2::record_version(&secret, call.principal, "family_edge", edge.id);
                let from_handle = v2::record_handle(&secret, call.principal, "family_member", edge.from_member_id);
                let to_handle = match edge.to_member_id {
                    Some(tid) => v2::record_handle(&secret, call.principal, "family_member", tid),
                    None => subject_handle.clone(),
                };
                let item = json!({
                    "id": handle,
                    "version": version,
                    "from_id": from_handle,
                    "to_id": to_handle,
                    "relationship": edge.relationship,
                    "src": edge.src_id,
                });
                backing.insert(handle.clone(), edge.id);
                items.push(((from_d, handle), item));
            }
            page(call, &view, items, edge_withheld, &backing)
        }
        "patterns" => {
            let relatives: Vec<ownhealth_rules::family::Relative> = rows
                .iter()
                .filter(|r| {
                    r.member
                        .linked_profile_id
                        .is_none_or(|lid| linked_handles.contains_key(&lid))
                })
                .map(|r| ownhealth_rules::family::Relative {
                    id: r.member.id,
                    relationship: r.member.relationship.clone(),
                    sex: r.member.sex_at_birth.clone(),
                    conditions: r.member.conditions.0.clone(),
                    src: r.member.citation().map(str::to_owned),
                })
                .collect();
            let doc = ownhealth_rules::family::document(&perm.profile.slug, cutoff.date_naive(), &relatives)?;
            let rendered = ownhealth_rules::family::render(&doc)?;
            let lang = call.principal.lang.as_str();

            let mut items = Vec::new();
            let mut not_assessed = Vec::new();
            for it in rendered["items"].as_array().into_iter().flatten() {
                let code = it["rule"].as_str().unwrap_or_default();
                if it["status"] == "not_assessed" {
                    not_assessed.push(json!(code));
                    continue;
                }
                if it["status"] != "present" {
                    continue;
                }
                let mut based_on: Vec<String> = it["src"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                based_on.sort_unstable();
                based_on.dedup();
                // The visible facts can match a pattern even when every citation is restricted.
                let primary_src = based_on.first().cloned();
                let title = pick_lang(&it["title"], lang);
                let item = json!({
                    "code": code,
                    "text": title,
                    "based_on": based_on,
                    "src": primary_src,
                });
                items.push(((code.to_owned(), None), item));
            }
            let member_srcs: HashMap<Uuid, &str> = rows
                .iter()
                .filter_map(|row| Some((row.member.id, row.member.citation()?)))
                .collect();
            let visible_members: Vec<Uuid> = visible_ids.into_keys().collect();
            for (member_id, hint) in
                ownhealth_rules::family::hints_at(&mut *call.conn, call.principal, &perm, cutoff, &visible_members)
                    .await?
            {
                let Some(src) = member_srcs.get(&member_id) else {
                    continue;
                };
                let rule = hint["rule"].as_str().unwrap_or_default();
                let code = format!("hint:{rule}");
                let finding = hint["gene"].as_str().or_else(|| hint["analyte"].as_str());
                let item = json!({
                    "code": code,
                    "text": pick_lang(&hint["title"], lang),
                    "based_on": [src],
                    "src": src,
                });
                items.push(((code, Some((member_id, finding.map(str::to_owned)))), item));
            }

            let mut answer = page(call, &view, items, member_withheld, &backing)?;
            answer.not_assessed = not_assessed;
            Ok(answer)
        }
        _ => Err(v2::bad_input().into()),
    }
}

// ----------------------------------------------------------------- ChangeDomains ----

pub static MEMBER_DOMAIN: ChangeDomain = ChangeDomain {
    kind: "family_member",
    available: |perm| perm.has("read:records") && perm.can("write"),
    action: |_| "write",
    fields_schema: member_fields_schema,
    authorize: |conn, ctx, draft| Box::pin(async move { authorize_member(conn, ctx, draft).await }),
    prepare: |conn, ctx, draft| {
        Box::pin(async move {
            let candidate = prepare_member(conn, ctx, &draft).await?;
            Ok(PreparedChange {
                payload: McpChange {
                    draft,
                    category: "read:records".into(),
                    sensitive: candidate.sensitive,
                    manage: false,
                    checks: Vec::new(),
                    previous_fields: candidate.before,
                    next_fields: Some(candidate.next),
                    required_documents: candidate.attach.iter().chain(&candidate.detach).copied().collect(),
                },
                document: None,
                sources: Vec::new(),
            })
        })
    },
    apply: |conn, ctx, change| Box::pin(async move { apply_member(conn, ctx, change).await }),
};

pub static EDGE_DOMAIN: ChangeDomain = ChangeDomain {
    kind: "family_edge",
    available: |perm| perm.has("read:records") && perm.may_read_sensitive("read:records") && perm.can("write"),
    action: |_| "write",
    fields_schema: edge_fields_schema,
    authorize: |conn, ctx, draft| Box::pin(async move { authorize_edge(conn, ctx, draft).await }),
    prepare: |conn, ctx, draft| {
        Box::pin(async move {
            let candidate = prepare_edge(conn, ctx, &draft).await?;
            Ok(PreparedChange {
                payload: McpChange {
                    draft,
                    category: "read:records".into(),
                    sensitive: true,
                    manage: false,
                    checks: Vec::new(),
                    previous_fields: candidate.before,
                    next_fields: None,
                    required_documents: Vec::new(),
                },
                document: None,
                sources: Vec::new(),
            })
        })
    },
    apply: |conn, ctx, change| Box::pin(async move { apply_edge(conn, ctx, change).await }),
};

const MEMBER_FIELDS: &[&str] = &[
    "ancestor_record",
    "relationship",
    "display_name",
    "sex_at_birth",
    "born_year",
    "born_date",
    "born_precision",
    "born_place",
    "deceased",
    "death_age",
    "death_date",
    "death_precision",
    "death_place",
    "notes",
    "attach_document_ids",
    "detach_document_ids",
    "linked_profile",
    "conditions",
    "sensitivity",
];

/// A closed code of the family catalog as the schema lists it: `enum` with every code and a
/// description that names each one in English, so an agent picks `cancer_breast` for "breast
/// cancer" without guessing. Without a loadable catalog the field stays a plain string.
fn catalog_code_schema(kind: &str) -> Value {
    let Ok(cat) = family::catalog() else {
        return json!({"type": "string", "minLength": 1, "maxLength": 64});
    };
    let (codes, named): (Vec<&str>, Vec<String>) = match kind {
        "relationship" => cat
            .relationships
            .iter()
            .map(|r| (r.code.as_str(), format!("{} = {}", r.code, r.en)))
            .unzip(),
        _ => cat
            .conditions
            .iter()
            .map(|c| (c.kind.as_str(), format!("{} = {}", c.kind, c.en)))
            .unzip(),
    };
    let lead = match kind {
        "relationship" => "The relative's relationship to this profile, an HL7 v3 RoleCode",
        _ => "The condition, a code of OwnHealth's family catalog ('other' needs detail)",
    };
    json!({"enum": codes, "description": format!("{lead}: {}.", named.join("; "))})
}

fn member_fields_schema() -> Value {
    let date = json!({"type": ["string", "null"], "pattern": "^[0-9]{4}(-[0-9]{2}(-[0-9]{2})?)?$"});
    let precision = json!({"enum": ["year", "month", "day", null]});
    let place = json!({"type": ["string", "null"], "maxLength": family::MAX_PLACE_CHARS});
    let notes = json!({"type": ["string", "null"], "maxLength": family::MAX_NOTES_CHARS});
    let documents = json!({
        "type": "array", "maxItems": family::MAX_DOCUMENT_CHANGES, "uniqueItems": true,
        "items": {"type": "string", "minLength": 1, "maxLength": 64},
        "description": "Document IDs or doc_id handles from the selected profile. The proposer and reviewer must be able to open each file. For an ancestor_record relative, attach takes evidence IDs from get_family_history view staged_evidence, and detach takes the evidence IDs listed on that relative's member record."
    });
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "relationship": catalog_code_schema("relationship"),
            "display_name": {"type": ["string", "null"], "minLength": 1, "maxLength": 200},
            "sex_at_birth": {"enum": ["female", "male", "unknown", null]},
            "born_year": {"type": ["integer", "null"], "minimum": 1, "maximum": 2200},
            "born_date": date,
            "born_precision": precision,
            "born_place": place,
            "deceased": {"type": "boolean"},
            "ancestor_record": {"type": "boolean", "description": "Create a deceased ancestor with one descendant link on this profile."},
            "death_date": date,
            "death_precision": precision,
            "death_place": place,
            "notes": notes,
            "attach_document_ids": documents,
            "detach_document_ids": documents,
            "death_age": {"type": ["integer", "null"], "minimum": 0, "maximum": 130},
            "linked_profile": {"type": ["string", "null"], "minLength": 1, "maxLength": 128},
            "conditions": {
                "type": "array",
                "maxItems": 40,
                "items": {
                    "type": "object",
                    "required": ["condition_kind"],
                    "additionalProperties": false,
                    "properties": {
                        "condition_kind": catalog_code_schema("condition_kind"),
                        "detail": {"type": ["string", "null"], "minLength": 1, "maxLength": 200},
                        "onset_age": {"type": ["integer", "null"], "minimum": 0, "maximum": 130},
                        "onset_approx": {"type": "boolean"},
                        "contributed_to_death": {"type": ["boolean", "null"]},
                        "source_note": notes,
                    },
                },
            },
            "sensitivity": {
                "type": "array",
                "uniqueItems": true,
                "items": {"enum": ["mental_health", "reproductive", "sexual_health"]},
            },
        }
    })
}

fn edge_fields_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "from_id": v2::id_schema(),
            "to_id": v2::id_schema(),
            "relationship": {"enum": ["parent_of"]},
        }
    })
}

fn has_sensitivity_labels(value: Option<&Value>) -> bool {
    value.and_then(Value::as_array).is_some_and(|labels| !labels.is_empty())
}

async fn resolve_member_handle(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    handle: &str,
) -> ToolResult<Option<Uuid>> {
    let profile_id = ctx.permission.profile.id;
    if ctx.principal.identity_mode == "full" {
        Ok(Uuid::parse_str(handle).ok())
    } else {
        let ids: Vec<Uuid> = sqlx::query_scalar("select id from family_member where profile_id = $1")
            .bind(profile_id)
            .fetch_all(&mut *conn)
            .await?;
        Ok(ids.into_iter().find(|id| {
            v2::record_handle(&ctx.runtime.settings.secret_key, ctx.principal, "family_member", *id) == handle
        }))
    }
}

async fn resolve_member_target(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<Option<Member>> {
    let Some(target) = &draft.target else {
        return Ok(None);
    };
    let id = resolve_member_handle(&mut *conn, ctx, &target.id)
        .await?
        .ok_or_else(unknown_record)?;
    let row = relatives::relative(&mut *conn, ctx.permission, id, family::Cutoff::Now)
        .await?
        .ok_or_else(unknown_record)?;
    Ok(Some(row))
}

async fn resolve_linked_profile(
    conn: &mut PgConnection,
    principal: &access::Principal,
    secret: &str,
    household_id: Uuid,
    self_profile_id: Uuid,
    raw: &str,
) -> ToolResult<Uuid> {
    let profiles = access::accessible_profiles(conn, principal).await?;
    for perm in profiles {
        if perm.profile.household_id != household_id
            || perm.profile.id == self_profile_id
            || !perm.has_ordinary_grant
            || !perm.own_scopes.contains("read:records")
        {
            continue;
        }
        let handle = v2::profile_handle(secret, principal, &perm);
        if handle == raw
            || (principal.identity_mode == "full" && (perm.profile.slug == raw || perm.profile.id.to_string() == raw))
        {
            return Ok(perm.profile.id);
        }
    }
    Err(unknown_record().into())
}

/// Retraction can remove edges; claiming a link can reveal an existing hidden relative.
fn member_change_needs_sensitive(draft: &ChangeDraft) -> bool {
    draft.op == ChangeOp::Retract
        || matches!(
            draft.fields.as_ref().and_then(|fields| fields.get("linked_profile")),
            Some(Value::String(_))
        )
}

async fn document_ids(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
    key: &str,
    shared: bool,
    ancestor: Option<Uuid>,
    member: Option<Uuid>,
) -> ToolResult<Vec<Uuid>> {
    let Some(value) = draft.fields.as_ref().and_then(|fields| fields.get(key)) else {
        return Ok(Vec::new());
    };
    let handles: Vec<String> = serde_json::from_value(value.clone()).map_err(|_| v2::bad_input())?;
    if handles.len() > family::MAX_DOCUMENT_CHANGES {
        return Err(v2::bad_input().into());
    }
    if handles.is_empty() {
        return Ok(Vec::new());
    }
    let mut ids = Vec::new();
    let perm = ctx.permission;
    if shared {
        let actor = ctx.principal.user_id.ok_or_else(unknown_record)?;
        let detach_from = if key == "detach_document_ids" {
            Some(ancestor.ok_or_else(unknown_record)?)
        } else {
            None
        };
        let secret = &ctx.runtime.settings.secret_key;
        let restricted = ctx.principal.identity_mode != "full";
        let visible = if !restricted {
            Vec::new()
        } else if let Some(ancestor) = detach_from {
            ancestors::documents(&mut *conn, ancestor, perm.may_read_sensitive("read:records"), None)
                .await?
                .into_iter()
                .map(|doc| doc.id)
                .collect()
        } else {
            ancestors::staged_documents(
                &mut *conn,
                perm.profile.id,
                actor,
                perm.may_read_sensitive("read:records"),
                None,
            )
            .await?
            .into_iter()
            .map(|row| row.document.id)
            .collect()
        };
        for handle in handles {
            // a shared link can hold its own profile documents, kept from a promotion
            if let (Some(_), Some(member)) = (detach_from, member)
                && let Some(id) = openable_profile_document(&mut *conn, perm, &handle).await?
                && !family::attached_documents(&mut *conn, member, &[id]).await?.is_empty()
            {
                ids.push(id);
                continue;
            }
            let id = if restricted {
                visible
                    .iter()
                    .copied()
                    .find(|&id| evidence_handle(secret, ctx.principal, id) == handle)
            } else {
                Uuid::parse_str(&handle).ok()
            }
            .ok_or_else(unknown_record)?;
            if !ancestors::evidence_for_proposer(&mut *conn, perm, id, actor, detach_from).await? {
                return Err(unknown_record().into());
            }
            ids.push(id);
        }
        return Ok(ids);
    }
    for handle in handles {
        ids.push(profile_document(&mut *conn, perm, &handle).await?);
    }
    Ok(ids)
}

/// Members' profile documents an agent may see, keyed by member: the caller's file grant and, as for
/// every document MCP shows, the provider policy ([`records::document_visible`]). A member with no
/// such document has no entry.
async fn agent_documents_for(
    conn: &mut PgConnection,
    perm: &Permission,
    members: &[Uuid],
) -> ToolResult<HashMap<Uuid, Vec<family::FamilyDocument>>> {
    let mut shown = family::visible_documents_for(&mut *conn, perm, members).await?;
    for docs in shown.values_mut() {
        let mut kept = Vec::with_capacity(docs.len());
        for doc in std::mem::take(docs) {
            if records::document_visible(&mut *conn, perm, doc.id).await? {
                kept.push(doc);
            }
        }
        *docs = kept;
    }
    shown.retain(|_, docs| !docs.is_empty());
    Ok(shown)
}

/// The profile document a handle (or, in full identity mode, a UUID) names, when the caller can open it
/// and MCP may show it ([`records::document_visible`]).
async fn profile_document(conn: &mut PgConnection, perm: &Permission, handle: &str) -> ToolResult<Uuid> {
    openable_profile_document(conn, perm, handle)
        .await?
        .ok_or_else(|| unknown_record().into())
}

/// [`profile_document`] that answers None for a handle naming no document the caller can open, and
/// fails only on an error reading the database.
async fn openable_profile_document(
    conn: &mut PgConnection,
    perm: &Permission,
    handle: &str,
) -> ToolResult<Option<Uuid>> {
    if let Ok(id) = Uuid::parse_str(handle) {
        return Ok(records::document_visible(&mut *conn, perm, id).await?.then_some(id));
    }
    // dated, undated or redacted: the one reading of a document handle
    let Some(prefix) = super::observations::doc_handle_digits(handle) else {
        return Ok(None);
    };
    let rows: Vec<Uuid> = sqlx::query_scalar(
        "select id from document where profile_id = $1
         and replace(id::text, '-', '') like $2",
    )
    .bind(perm.profile.id)
    .bind(format!("{prefix}%"))
    .fetch_all(&mut *conn)
    .await?;
    let mut found = None;
    for id in rows {
        if records::document_visible(&mut *conn, perm, id).await? && found.replace(id).is_some() {
            return Ok(None);
        }
    }
    Ok(found)
}

fn optional_field<T: DeserializeOwned>(patch: &Map<String, Value>, key: &str, old: Option<T>) -> ToolResult<Option<T>> {
    match patch.get(key) {
        Some(value) => serde_json::from_value(value.clone()).map_err(|_| v2::bad_input().into()),
        None => Ok(old),
    }
}

async fn authorize_member(conn: &mut PgConnection, ctx: &ChangeContext<'_>, draft: &ChangeDraft) -> ToolResult<()> {
    if !ctx.permission.has("read:records") || !ctx.permission.can("write") {
        return Err(v2::scope_missing_on(ctx.permission, &["read:records", v2::WRITE_GRANT]).into());
    }
    // the stored relative is read with the caller's permission (`relatives::relative`, below), which
    // checks its whole sensitivity
    // gate: labels, the labels a draft sets
    let new_labels = draft.fields.as_ref().and_then(|fields| fields.get("sensitivity"));
    if (member_change_needs_sensitive(draft) || has_sensitivity_labels(new_labels))
        && !ctx.permission.may_read_sensitive("read:records")
    {
        return Err(v2::scope_missing_on(ctx.permission, &["read:records", "read:sensitive"]).into());
    }
    let row = resolve_member_target(&mut *conn, ctx, draft).await?;
    if let Some(ancestor) = row.as_ref().and_then(|row| row.ancestor_id)
        && draft.op == ChangeOp::Correct
    {
        let user = ctx.principal.user_id.ok_or_else(unknown_record)?;
        if !ancestors::can_edit(&mut *conn, ancestor, user).await? {
            return Err(unknown_record().into());
        }
    }
    if let Some(Value::String(raw_link)) = draft.fields.as_ref().and_then(|f| f.get("linked_profile")) {
        resolve_linked_profile(
            &mut *conn,
            ctx.principal,
            &ctx.runtime.settings.secret_key,
            ctx.permission.profile.household_id,
            ctx.permission.profile.id,
            raw_link,
        )
        .await?;
    }
    Ok(())
}

struct MemberChange {
    target: Option<Uuid>,
    member: Option<MemberIn>,
    link: LinkChange,
    linked_profile_id: Option<Uuid>,
    before: Map<String, Value>,
    /// What approval stores for each field the patch names or changes (`McpChange::next_fields`).
    next: Map<String, Value>,
    sensitive: bool,
    keep_documents: bool,
    shared: bool,
    attach: Vec<Uuid>,
    detach: Vec<Uuid>,
}

fn parse_conditions(value: &Value) -> ToolResult<Vec<FamilyCondition>> {
    let arr = value.as_array().ok_or_else(v2::bad_input)?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item.as_object().ok_or_else(v2::bad_input)?;
        let kind = obj
            .get("condition_kind")
            .and_then(Value::as_str)
            .ok_or_else(v2::bad_input)?
            .to_string();
        let text = match obj.get("detail") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return Err(v2::bad_input().into()),
        };
        let onset_age = match obj.get("onset_age") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                v.as_i64()
                    .and_then(|n| i32::try_from(n).ok())
                    .ok_or_else(v2::bad_input)?,
            ),
        };
        let onset_approx = match obj.get("onset_approx") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(v2::bad_input().into()),
        };
        out.push(FamilyCondition {
            kind,
            text,
            code_system: None,
            code: None,
            onset_age,
            onset_approx,
            contributed_to_death: optional_field(obj, "contributed_to_death", None)?,
            source_note: optional_field(obj, "source_note", None)?,
        });
    }
    Ok(out)
}

async fn prepare_member(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<MemberChange> {
    let old = resolve_member_target(&mut *conn, ctx, draft).await?;
    let secret = &ctx.runtime.settings.secret_key;
    let profile_id = ctx.permission.profile.id;
    let household_id = ctx.permission.profile.household_id;

    let mut before = Map::new();
    let mut masked_old = false;
    if let Some(row) = &old
        && let Some(target) = &draft.target
    {
        if row.status != "current" || target.version != member_version(secret, ctx.principal, row) {
            return Err(v2::stale_version().into());
        }
        let linked_readable = match row.linked_profile_id {
            Some(lid) => {
                let handles = readable_linked_handles(&mut *conn, ctx.principal, secret, household_id).await?;
                handles.contains_key(&lid)
            }
            None => true,
        };
        masked_old = row.linked_profile_id.is_some() && !linked_readable;
        before.insert("relationship".into(), json!(row.relationship));
        if let Some(sex) = &row.sex_at_birth {
            before.insert("sex_at_birth".into(), json!(sex));
        }
        before.insert("deceased".into(), json!(row.deceased));
        // gate: labels shown, not a read
        if !row.sensitivity.is_empty() {
            before.insert("sensitivity".into(), json!(row.sensitivity));
        }
        if !masked_old {
            if let Some(name) = &row.display_name {
                before.insert("display_name".into(), json!(name));
            }
            if let Some(born) = row.born_year {
                before.insert("born_year".into(), json!(born));
            }
            if let Some(age) = row.death_age {
                before.insert("death_age".into(), json!(age));
            }
            before.insert("conditions".into(), json!(row.conditions.0));
            before.extend([
                ("born_date".into(), json!(row.born_date)),
                ("born_precision".into(), json!(row.born_precision)),
                ("born_place".into(), json!(row.born_place)),
                ("death_date".into(), json!(row.death_date)),
                ("death_precision".into(), json!(row.death_precision)),
                ("death_place".into(), json!(row.death_place)),
                ("notes".into(), json!(row.notes)),
            ]);
        }
    }

    let was_sensitive = old.as_ref().is_some_and(Member::is_sensitive);
    if draft.op == ChangeOp::Retract {
        return Ok(MemberChange {
            target: old.as_ref().map(|r| r.id),
            member: None,
            link: LinkChange::Keep,
            linked_profile_id: None,
            before,
            next: Map::new(),
            sensitive: true,
            keep_documents: false,
            shared: false,
            attach: Vec::new(),
            detach: Vec::new(),
        });
    }

    let patch = draft.fields.as_ref().ok_or_else(v2::bad_input)?;
    for key in patch.keys() {
        if !MEMBER_FIELDS.contains(&key.as_str()) {
            return Err(v2::bad_input().into());
        }
    }
    if masked_old && !matches!(patch.get("linked_profile"), Some(Value::Null)) {
        return Err(v2::bad_input().into());
    }

    let relationship = match patch.get("relationship") {
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err(v2::bad_input().into()),
        None => old.as_ref().map(|r| r.relationship.clone()).ok_or_else(v2::bad_input)?,
    };
    if old
        .as_ref()
        .is_some_and(|row| row.ancestor_id.is_some() && row.relationship != relationship)
    {
        return Err(v2::bad_input().into());
    }
    let display_name = match patch.get("display_name") {
        Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(v2::bad_input().into()),
        None => {
            if masked_old {
                None
            } else {
                old.as_ref().and_then(|r| r.display_name.clone())
            }
        }
    };
    let sex_at_birth = match patch.get("sex_at_birth") {
        Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(v2::bad_input().into()),
        None => old.as_ref().and_then(|r| r.sex_at_birth.clone()),
    };
    let visible_old = old.as_ref().filter(|_| !masked_old);
    let old_year = visible_old.and_then(|row| row.born_year);
    let born_year = optional_field(
        patch,
        "born_year",
        old_year.filter(|_| !patch.contains_key("born_date")),
    )?;
    let legacy_birth_change =
        !patch.contains_key("born_date") && patch.contains_key("born_year") && born_year != old_year;
    let born_date = optional_field(
        patch,
        "born_date",
        visible_old
            .filter(|_| !legacy_birth_change)
            .and_then(|row| row.born_date.clone()),
    )?;
    let born_precision = optional_field(
        patch,
        "born_precision",
        visible_old
            .filter(|row| row.born_date == born_date)
            .and_then(|row| row.born_precision),
    )?;
    let death_date = optional_field(patch, "death_date", visible_old.and_then(|row| row.death_date.clone()))?;
    let death_precision = optional_field(
        patch,
        "death_precision",
        visible_old
            .filter(|row| row.death_date == death_date)
            .and_then(|row| row.death_precision),
    )?;
    let deceased = match patch.get("deceased") {
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(v2::bad_input().into()),
        None => old.as_ref().is_some_and(|r| r.deceased),
    };
    let death_age = optional_field(patch, "death_age", None)?;
    let recorded_death_age = visible_old
        .filter(|_| deceased && !patch.contains_key("death_age"))
        .and_then(|row| row.death_age);
    let conditions = match patch.get("conditions") {
        Some(v) => parse_conditions(v)?,
        None => {
            if masked_old {
                Vec::new()
            } else {
                old.as_ref().map(|r| r.conditions.0.clone()).unwrap_or_default()
            }
        }
    };
    // gate: labels, the labels a patch writes, never an access check
    let sensitivity = match patch.get("sensitivity") {
        Some(Value::Array(arr)) => {
            let mut labels = Vec::with_capacity(arr.len());
            for v in arr {
                labels.push(v.as_str().ok_or_else(v2::bad_input)?.to_string());
            }
            labels
        }
        Some(_) => return Err(v2::bad_input().into()),
        None => old.as_ref().map(|r| r.sensitivity.clone()).unwrap_or_default(),
    };
    let (link, linked_profile_id) = match patch.get("linked_profile") {
        None => (LinkChange::Keep, old.as_ref().and_then(|r| r.linked_profile_id)),
        Some(Value::Null) => (LinkChange::Remove, None),
        Some(Value::String(raw)) => {
            let lid = resolve_linked_profile(&mut *conn, ctx.principal, secret, household_id, profile_id, raw).await?;
            if family::link_is_taken(&mut *conn, profile_id, lid, old.as_ref().map(|row| row.id)).await? {
                return Err(v2::bad_input().into());
            }
            (LinkChange::To(lid), Some(lid))
        }
        Some(_) => return Err(v2::bad_input().into()),
    };

    let member = MemberIn {
        profile_id,
        relationship,
        display_name,
        sex_at_birth,
        born_year,
        born_date,
        born_precision,
        born_place: optional_field(patch, "born_place", visible_old.and_then(|row| row.born_place.clone()))?,
        deceased,
        death_age,
        death_date,
        death_precision,
        death_place: optional_field(
            patch,
            "death_place",
            visible_old.and_then(|row| row.death_place.clone()),
        )?,
        notes: optional_field(patch, "notes", visible_old.and_then(|row| row.notes.clone()))?,
        conditions,
        sensitivity: sensitivity.clone(),
        fhir: None,
        restricted: false,
        queued_before_dates: false,
        queued_before_onset_limit: false,
        drop_late_onsets: false,
        late_onsets: Vec::new(),
        from_file: false,
    }
    // Nothing of a version the caller may not read decides the new one.
    .normalized_correction(visible_old, recorded_death_age)
    .map_err(|e| v2::invalid_field("fields", e))?;

    if patch.get("deceased") == Some(&Value::Bool(false)) && member.deceased {
        return Err(v2::bad_input().into());
    }
    let existing_shared = old.as_ref().is_some_and(|row| row.ancestor_id.is_some());
    let shared = optional_field(patch, "ancestor_record", None)?.unwrap_or(existing_shared);
    if (existing_shared && !shared)
        || (shared
            && (!member.deceased
                || linked_profile_id.is_some()
                || old.as_ref().is_some_and(|r| r.linked_profile_id.is_some())))
    {
        return Err(v2::bad_input().into());
    }
    if shared
        && !existing_shared
        && let Some(row) = &old
    {
        ancestors::ensure_promotable(&mut *conn, row.id)
            .await
            .map_err(|error| match error {
                ownhealth_core::Error::Invalid(message) => {
                    super::Fail::from(crate::envelope::ToolError::new("bad_input", message, None))
                }
                other => super::Fail::from(other),
            })?;
    }
    // the new version's own sensitivity, with the old version's full sensitivity
    let is_sensitive = member_change_needs_sensitive(draft) || was_sensitive || member.is_sensitive();
    // Every field as approval stores it, after normalization: names, places, notes and condition
    // details trimmed or emptied to null, a default sex for the relationship, a year-precision
    // birth date for a birth year (and the year for a date), a death age the dates set or drop, and
    // `deceased` set by a death date, place or contributing condition. The card shows each field
    // the patch names and each one approval changes without naming it.
    let stored = [
        ("relationship", json!(member.relationship)),
        ("display_name", json!(member.display_name)),
        ("sex_at_birth", json!(member.sex_at_birth)),
        ("born_year", json!(member.born_year)),
        ("born_date", json!(member.born_date)),
        ("born_precision", json!(member.born_precision)),
        ("born_place", json!(member.born_place)),
        ("deceased", json!(member.deceased)),
        ("death_age", json!(member.death_age)),
        ("death_date", json!(member.death_date)),
        ("death_precision", json!(member.death_precision)),
        ("death_place", json!(member.death_place)),
        ("notes", json!(member.notes)),
        ("conditions", json!(member.conditions)),
        ("sensitivity", json!(member.sensitivity)),
    ];
    let mut next = Map::new();
    for (field, value) in stored {
        // what the reviewer may already see of this field: a masked link hides all but these
        let was = match field {
            "relationship" => old.as_ref().map(|row| json!(row.relationship)),
            "sex_at_birth" => old.as_ref().map(|row| json!(row.sex_at_birth)),
            "deceased" => old.as_ref().map(|row| json!(row.deceased)),
            "sensitivity" => old.as_ref().map(|row| json!(row.sensitivity)),
            _ => visible_old.map(|row| match field {
                "display_name" => json!(row.display_name),
                "born_year" => json!(row.born_year),
                "born_date" => json!(row.born_date),
                "born_precision" => json!(row.born_precision),
                "born_place" => json!(row.born_place),
                "death_age" => json!(row.death_age),
                "death_date" => json!(row.death_date),
                "death_precision" => json!(row.death_precision),
                "death_place" => json!(row.death_place),
                "notes" => json!(row.notes),
                _ => json!(row.conditions.0),
            }),
        };
        let changed = match &was {
            Some(was) => *was != value,
            // a new relative, or a field the reviewer cannot see: show what approval fills in
            None => !(value.is_null() || value == json!([]) || value == json!(false)),
        };
        if patch.contains_key(field) || changed {
            if let Some(was) = was {
                before.entry(field).or_insert(was);
            }
            next.insert(field.into(), value);
        }
    }
    before.retain(|k, _| {
        patch.contains_key(k) || matches!(k.as_str(), "relationship" | "display_name") || next.contains_key(k)
    });
    let ancestor = old.as_ref().and_then(|row| row.ancestor_id);
    Ok(MemberChange {
        target: old.as_ref().map(|r| r.id),
        member: Some(member),
        link,
        linked_profile_id,
        before,
        next,
        sensitive: is_sensitive,
        keep_documents: !masked_old,
        shared,
        attach: document_ids(&mut *conn, ctx, draft, "attach_document_ids", shared, ancestor, None).await?,
        detach: document_ids(
            conn,
            ctx,
            draft,
            "detach_document_ids",
            shared,
            ancestor,
            old.as_ref().map(|r| r.id),
        )
        .await?,
    })
}

async fn apply_member(
    conn: &mut PgConnection,
    ctx: &ReviewContext<'_>,
    change: &McpChange,
) -> ToolResult<AppliedChange> {
    if member_change_needs_sensitive(&change.draft) && !ctx.reviewer_permission.may_read_sensitive("read:records") {
        return Err(v2::scope_missing().into());
    }
    let profile_id = ctx.proposer.permission.profile.id;
    family::shared::lock_history_of_profile(&mut *conn, profile_id).await?;
    access::lock_profile_for_update(&mut *conn, profile_id).await?;
    if let Some(old) = resolve_member_target(&mut *conn, &ctx.proposer, &change.draft).await? {
        if let Some(ancestor) = old.ancestor_id {
            // Recheck the proposal's version while edits from every descendant are serialized.
            ancestors::lock(&mut *conn, &[ancestor]).await?;
        }
        sqlx::query("select id from family_member where id = $1 for update")
            .bind(old.id)
            .execute(&mut *conn)
            .await?;
    }
    // The reviewer must be able to see a newly claimed link before the duplicate-link
    // check runs, or that check would tell masked links apart from free ones.
    if let Some(Value::String(raw)) = change.draft.fields.as_ref().and_then(|f| f.get("linked_profile")) {
        let secret = &ctx.proposer.runtime.settings.secret_key;
        let household_id = ctx.proposer.permission.profile.household_id;
        let lid = resolve_linked_profile(
            &mut *conn,
            ctx.proposer.principal,
            secret,
            household_id,
            profile_id,
            raw,
        )
        .await?;
        let reviewer_links = readable_linked_handles(&mut *conn, ctx.reviewer, secret, household_id).await?;
        if !reviewer_links.contains_key(&lid) {
            return Err(v2::scope_missing().into());
        }
    }
    let candidate = prepare_member(&mut *conn, &ctx.proposer, &change.draft).await?;
    if candidate.sensitive && !ctx.reviewer_permission.may_read_sensitive("read:records") {
        return Err(v2::scope_missing().into());
    }
    if let Some(lid) = candidate.linked_profile_id {
        let reviewer_links = readable_linked_handles(
            &mut *conn,
            ctx.reviewer,
            &ctx.proposer.runtime.settings.secret_key,
            ctx.proposer.permission.profile.household_id,
        )
        .await?;
        if !reviewer_links.contains_key(&lid) {
            return Err(v2::scope_missing().into());
        }
    }
    if !candidate
        .attach
        .iter()
        .chain(&candidate.detach)
        .copied()
        .eq(change.required_documents.iter().copied())
    {
        return Err(unknown_record().into());
    }
    let keep_documents = candidate.keep_documents;
    let reason = change.draft.reason.as_deref().unwrap_or_default();
    let source = SrcIn {
        actor_kind: "token".into(),
        actor_id: ctx.proposer.principal.user_id,
        profile_id: Some(profile_id),
        import_ref: Some(format!("proposal#{}", ctx.proposal_id)),
        ..SrcIn::new("agent_proposal")
    };
    let (id, src) = match (candidate.target, candidate.member) {
        (None, Some(member)) if candidate.shared => {
            // The reviewed draft becomes the proposer's ancestor; reviewers do not take ownership.
            let result = ancestors::create(
                conn,
                &member,
                &SrcRef::New(source),
                "person",
                ctx.proposer.principal.user_id,
            )
            .await?;
            (result.id, result.src_id)
        }
        (Some(old_id), Some(member)) if candidate.shared => {
            let row = relatives::changeable(conn, ctx.proposer.permission, old_id)
                .await?
                .ok_or_else(unknown_record)?;
            if change.draft.target.as_ref().is_some_and(|target| {
                target.version
                    != member_version(&ctx.proposer.runtime.settings.secret_key, ctx.proposer.principal, &row)
            }) {
                return Err(v2::stale_version().into());
            }
            let proposer = ctx.proposer.principal.user_id.ok_or_else(unknown_record)?;
            if let Some(ancestor) = row.ancestor_id {
                let reviewer = ctx.reviewer.user_id.ok_or_else(unknown_record)?;
                if !ancestors::can_edit(conn, ancestor, reviewer).await? {
                    return Err(unknown_record().into());
                }
                let (_, source) = ancestors::correct_from(conn, &row, &member, proposer, &SrcRef::New(source), reason)
                    .await
                    .map_err(|error| match error {
                        ownhealth_core::Error::Lifecycle(_) => super::Fail::from(v2::stale_version()),
                        other => super::Fail::from(other),
                    })?;
                (old_id, source)
            } else {
                let committed = ancestors::promote(conn, &row, &member, &SrcRef::New(source), proposer, reason).await?;
                (committed.id, committed.src_id)
            }
        }
        (None, Some(member)) => {
            let link = match candidate.link {
                LinkChange::To(lid) => Some(lid),
                _ => None,
            };
            let result = family::add(conn, &member, &SrcRef::New(source), "person", None, link)
                .await
                .map_err(|e| match e {
                    ownhealth_core::Error::Invalid(_) => v2::bad_input().into(),
                    other => super::Fail::from(other),
                })?;
            (result.id, result.src_id)
        }
        (Some(old_id), Some(member)) => {
            let result = family::supersede(
                conn,
                old_id,
                &member,
                &SrcRef::New(source),
                "person",
                reason,
                candidate.link,
            )
            .await
            .map_err(|e| match e {
                ownhealth_core::Error::Invalid(_) => v2::bad_input().into(),
                ownhealth_core::Error::Lifecycle(_) => v2::stale_version().into(),
                other => super::Fail::from(other),
            })?;
            (result.id, result.src_id)
        }
        (Some(old_id), None) => {
            family::retract(conn, old_id, reason).await.map_err(|e| match e {
                ownhealth_core::Error::Invalid(_) => v2::bad_input().into(),
                ownhealth_core::Error::Lifecycle(_) => v2::stale_version().into(),
                other => super::Fail::from(other),
            })?;
            (old_id, create_src(conn, &source).await?)
        }
        (None, None) => return Err(v2::bad_input().into()),
    };
    if change.draft.op != ChangeOp::Retract {
        if candidate.shared {
            let ancestor = relatives::ancestor_of(conn, ctx.proposer.permission, id)
                .await?
                .ok_or_else(unknown_record)?;
            let actor = ctx.proposer.principal.user_id.ok_or_else(unknown_record)?;
            // a detach names shared evidence or one of this link's own profile documents
            let private = family::own_attached_documents(conn, ctx.proposer.permission, id, &candidate.detach).await?;
            family::change_documents(conn, id, &[], &private, true).await?;
            let evidence: Vec<Uuid> = candidate
                .detach
                .iter()
                .copied()
                .filter(|doc| !private.contains(doc))
                .collect();
            ancestors::change_documents(
                conn,
                ctx.proposer.permission,
                ancestor,
                actor,
                &candidate.attach,
                &evidence,
            )
            .await
            .map_err(|e| match e {
                ownhealth_core::Error::NotFound(_) => super::Fail::from(unknown_record()),
                other => super::Fail::from(other),
            })?;
        } else {
            family::change_documents(conn, id, &candidate.attach, &candidate.detach, keep_documents).await?;
        }
    }
    Ok(AppliedChange {
        ids: vec![id],
        src_ids: vec![src],
    })
}

// ----------------------------------------------------------------- family_edge ----

async fn resolve_edge_target(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<Option<FamilyEdge>> {
    let Some(target) = &draft.target else {
        return Ok(None);
    };
    let profile_id = ctx.permission.profile.id;
    let id = if ctx.principal.identity_mode == "full" {
        Uuid::parse_str(&target.id).ok()
    } else {
        let ids: Vec<Uuid> = sqlx::query_scalar("select id from family_edge where profile_id = $1")
            .bind(profile_id)
            .fetch_all(&mut *conn)
            .await?;
        ids.into_iter().find(|id| {
            v2::record_handle(&ctx.runtime.settings.secret_key, ctx.principal, "family_edge", *id) == target.id
        })
    }
    .ok_or_else(unknown_record)?;
    let edge = family::get_edge(&mut *conn, id)
        .await?
        .filter(|e| e.profile_id == profile_id)
        .ok_or_else(unknown_record)?;
    Ok(Some(edge))
}

async fn resolve_current_member(conn: &mut PgConnection, ctx: &ChangeContext<'_>, handle: &str) -> ToolResult<Uuid> {
    let id = resolve_member_handle(&mut *conn, ctx, handle)
        .await?
        .ok_or_else(unknown_record)?;
    let row = relatives::relative(&mut *conn, ctx.permission, id, family::Cutoff::Now)
        .await?
        .filter(|m| m.status == "current")
        .ok_or_else(unknown_record)?;
    Ok(row.id)
}

async fn resolve_edge_to(conn: &mut PgConnection, ctx: &ChangeContext<'_>, handle: &str) -> ToolResult<Option<Uuid>> {
    let subject_handle = v2::profile_handle(&ctx.runtime.settings.secret_key, ctx.principal, ctx.permission);
    if handle == "self"
        || handle == "me"
        || handle == subject_handle
        || (ctx.principal.identity_mode == "full"
            && (handle == ctx.permission.profile.slug || handle == ctx.permission.profile.id.to_string()))
    {
        return Ok(None);
    }
    Ok(Some(resolve_current_member(conn, ctx, handle).await?))
}

/// Gate `family_edge` mutations uniformly on `read:sensitive` BEFORE any target or endpoint lookup
/// so callers without `read:sensitive` cannot probe sensitive relatives or hidden cycles.
fn require_edge_graph_permission(perm: &Permission) -> ToolResult<()> {
    if perm.has("read:records") && perm.may_read_sensitive("read:records") && perm.can("write") {
        return Ok(());
    }
    Err(v2::scope_missing_on(perm, &["read:records", "read:sensitive", v2::WRITE_GRANT]).into())
}

async fn authorize_edge(conn: &mut PgConnection, ctx: &ChangeContext<'_>, draft: &ChangeDraft) -> ToolResult<()> {
    require_edge_graph_permission(ctx.permission)?;
    resolve_edge_target(&mut *conn, ctx, draft).await?;
    if let Some(fields) = &draft.fields {
        if let Some(Value::String(from_h)) = fields.get("from_id") {
            resolve_current_member(&mut *conn, ctx, from_h).await?;
        }
        if let Some(Value::String(to_h)) = fields.get("to_id") {
            resolve_edge_to(&mut *conn, ctx, to_h).await?;
        }
    }
    Ok(())
}

struct EdgeChange {
    target: Option<Uuid>,
    edge: Option<EdgeIn>,
    before: Map<String, Value>,
}

fn creates_cycle(edges: &[FamilyEdge], exclude_id: Option<Uuid>, from_id: Uuid, to_id: Option<Uuid>) -> bool {
    let Some(target) = to_id else {
        return false;
    };
    if from_id == target {
        return true;
    }
    let mut parents: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
    for e in edges {
        if Some(e.id) == exclude_id || e.relationship != family::EDGE_PARENT_OF {
            continue;
        }
        if let Some(child) = e.to_member_id {
            parents.entry(child).or_default().push(e.from_member_id);
        }
    }
    let mut stack = vec![from_id];
    let mut seen = BTreeSet::new();
    while let Some(node) = stack.pop() {
        if !seen.insert(node) {
            continue;
        }
        if let Some(ps) = parents.get(&node) {
            for &p in ps {
                if p == target {
                    return true;
                }
                stack.push(p);
            }
        }
    }
    false
}

async fn prepare_edge(conn: &mut PgConnection, ctx: &ChangeContext<'_>, draft: &ChangeDraft) -> ToolResult<EdgeChange> {
    require_edge_graph_permission(ctx.permission)?;
    let old = resolve_edge_target(&mut *conn, ctx, draft).await?;
    let secret = &ctx.runtime.settings.secret_key;
    let profile_id = ctx.permission.profile.id;
    let subject_handle = v2::profile_handle(secret, ctx.principal, ctx.permission);

    let mut before = Map::new();
    if let Some(e) = &old
        && let Some(target) = &draft.target
    {
        if e.status != "current" || target.version != v2::record_version(secret, ctx.principal, "family_edge", e.id) {
            return Err(v2::stale_version().into());
        }
        before.insert(
            "from_id".into(),
            json!(v2::record_handle(
                secret,
                ctx.principal,
                "family_member",
                e.from_member_id
            )),
        );
        before.insert(
            "to_id".into(),
            json!(match e.to_member_id {
                Some(tid) => v2::record_handle(secret, ctx.principal, "family_member", tid),
                None => subject_handle,
            }),
        );
        before.insert("relationship".into(), json!(e.relationship));
    }

    if draft.op == ChangeOp::Retract {
        return Ok(EdgeChange {
            target: old.as_ref().map(|e| e.id),
            edge: None,
            before,
        });
    }

    let patch = draft.fields.as_ref().ok_or_else(v2::bad_input)?;
    for key in patch.keys() {
        if !matches!(key.as_str(), "from_id" | "to_id" | "relationship") {
            return Err(v2::bad_input().into());
        }
    }
    let from_member_id = match patch.get("from_id") {
        Some(Value::String(h)) => resolve_current_member(&mut *conn, ctx, h).await?,
        Some(_) => return Err(v2::bad_input().into()),
        None => old.as_ref().map(|e| e.from_member_id).ok_or_else(v2::bad_input)?,
    };
    let to_member_id = match patch.get("to_id") {
        Some(Value::String(h)) => resolve_edge_to(&mut *conn, ctx, h).await?,
        Some(_) => return Err(v2::bad_input().into()),
        None => old.as_ref().ok_or_else(v2::bad_input)?.to_member_id,
    };
    let relationship = match patch.get("relationship") {
        Some(Value::String(r)) if r == family::EDGE_PARENT_OF => r.clone(),
        Some(_) => return Err(v2::bad_input().into()),
        None => old.as_ref().map(|e| e.relationship.clone()).ok_or_else(v2::bad_input)?,
    };
    if Some(from_member_id) == to_member_id {
        return Err(v2::bad_input().into());
    }
    let existing = family::list_edges(&mut *conn, profile_id).await?;
    let exclude_id = old.as_ref().map(|e| e.id);
    if existing.iter().any(|e| {
        Some(e.id) != exclude_id
            && e.from_member_id == from_member_id
            && e.to_member_id == to_member_id
            && e.relationship == relationship
    }) {
        return Err(v2::bad_input().into());
    }
    if creates_cycle(&existing, exclude_id, from_member_id, to_member_id) {
        return Err(v2::bad_input().into());
    }

    Ok(EdgeChange {
        target: exclude_id,
        edge: Some(EdgeIn {
            profile_id,
            from_member_id,
            to_member_id,
            relationship,
        }),
        before,
    })
}

async fn apply_edge(conn: &mut PgConnection, ctx: &ReviewContext<'_>, change: &McpChange) -> ToolResult<AppliedChange> {
    if !ctx.reviewer_permission.may_read_sensitive("read:records") {
        return Err(v2::scope_missing().into());
    }
    let profile_id = ctx.proposer.permission.profile.id;
    family::shared::lock_history_of_profile(&mut *conn, profile_id).await?;
    access::lock_profile_for_update(&mut *conn, profile_id).await?;
    if let Some(old) = resolve_edge_target(&mut *conn, &ctx.proposer, &change.draft).await? {
        sqlx::query("select id from family_edge where id = $1 for update")
            .bind(old.id)
            .execute(&mut *conn)
            .await?;
    }
    let candidate = prepare_edge(&mut *conn, &ctx.proposer, &change.draft).await?;
    let reason = change.draft.reason.as_deref().unwrap_or_default();
    let source = SrcIn {
        actor_kind: "token".into(),
        actor_id: ctx.proposer.principal.user_id,
        profile_id: Some(profile_id),
        import_ref: Some(format!("proposal#{}", ctx.proposal_id)),
        ..SrcIn::new("agent_proposal")
    };
    let (id, src) = match (candidate.target, candidate.edge) {
        (None, Some(edge)) => {
            let result = family::add_edge(conn, &edge, &SrcRef::New(source), "person", None)
                .await
                .map_err(|e| match e {
                    ownhealth_core::Error::Invalid(_) => v2::bad_input().into(),
                    other => super::Fail::from(other),
                })?;
            (result.id, result.src_id)
        }
        (Some(old_id), Some(edge)) => {
            let result = family::supersede_edge(conn, old_id, &edge, &SrcRef::New(source), "person", reason)
                .await
                .map_err(|e| match e {
                    ownhealth_core::Error::Invalid(_) => v2::bad_input().into(),
                    ownhealth_core::Error::Lifecycle(_) => v2::stale_version().into(),
                    other => super::Fail::from(other),
                })?;
            (result.id, result.src_id)
        }
        (Some(old_id), None) => {
            family::retract_edge(conn, old_id, reason).await.map_err(|e| match e {
                ownhealth_core::Error::Invalid(_) => v2::bad_input().into(),
                ownhealth_core::Error::Lifecycle(_) => v2::stale_version().into(),
                other => super::Fail::from(other),
            })?;
            (old_id, create_src(conn, &source).await?)
        }
        (None, None) => return Err(v2::bad_input().into()),
    };
    Ok(AppliedChange {
        ids: vec![id],
        src_ids: vec![src],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relinked_shared_relative_keeps_its_place_in_the_pages() {
        let mut principal = access::Principal::session(Uuid::new_v4(), Uuid::new_v4());
        let profile = Uuid::new_v4();
        let mut first = Member::shell(profile, "GGRFTH");
        first.id = Uuid::new_v4();
        first.ancestor_id = Some(Uuid::new_v4());
        let mut relinked = first.clone();
        relinked.id = Uuid::new_v4();
        let mut local = Member::shell(profile, "GGRFTH");
        local.id = Uuid::new_v4();
        for mode in ["full", "pseudonymous"] {
            principal.identity_mode = mode.into();
            let cat = family::catalog().expect("the relationship catalog");
            let key = |m: &Member| {
                let handle = v2::record_handle("synthetic secret", &principal, "family_member", m.id);
                member_sort_key("synthetic secret", &principal, cat, m, &handle)
            };
            // the whole key: no part of it reads the edges, which a relink moves (#305 review round 6)
            assert_eq!(key(&first), key(&relinked), "{mode}");
            assert_eq!(
                key(&first).0,
                3,
                "{mode}: a shared relative's depth is its relationship's"
            );
            // #328 review round 5: a local relative's depth is its relationship's too, one definition
            let handle = v2::record_handle("synthetic secret", &principal, "family_member", local.id);
            assert_eq!(key(&local), (3, handle), "{mode}");
            let mut father = Member::shell(profile, "FTH");
            father.id = Uuid::new_v4();
            assert_eq!(key(&father).0, 1, "{mode}: a local father sorts at depth 1");
            assert_ne!(key(&first), key(&local), "{mode}");
        }
    }
}
