//! The stored inputs of shared ancestors and the reads that resolve them
//! (`docs/design/shared-ancestor-sources.md`, sections 5.2 to 5.4).
//!
//! Every reader takes the inputs of an ancestor from one place ([`load`]): the eligible
//! publications (`family_eligible_publication`, or `family_eligible_publication_at` for an as-of
//! read) and the authored changes. [`super::resolve::resolve`] turns them into facts. Every writer
//! adds inputs under the household's history head, which it locks before any other write lock.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use super::resolve::{
    self, AuthoredChange, EligiblePublication, Facts, Inputs, Op, Provenance, Resolved, Support, Unit,
};
use super::{FamilyCondition, Member, RevisionCitation};
use crate::error::{Error, Result};

/// How many times a read in a read committed transaction starts again when the family history moved
/// under it, before it gives up.
const SNAPSHOT_TRIES: u8 = 8;

/// One state of the family history for a read of several statements that pairs links with resolved
/// facts (#305 review round 5). On a connection outside a transaction the read runs in its own
/// repeatable read transaction. Inside a repeatable read or serializable transaction it borrows the
/// caller's snapshot. Inside a read committed transaction it reads the history heads of `households`
/// before and after, and otherwise the read starts again; PostgreSQL fixes a transaction's isolation
/// at its first statement, so a read inside a caller's read committed transaction cannot take a
/// snapshot of its own. It takes no lock, so it fits any lock order. Use it as
/// `loop { read(snap.conn()); if snap.settled().await? { break } }`, then [`Snapshot::finish`].
///
/// Equal heads mean one state because every write of the history advances its household's head in
/// the transaction that writes, and the database makes that so (#305 review round 6): a trigger on
/// the history tables advances the head on every write that changes what a read sees, the link and
/// unlink of a relative, a placement's open and close, a publication, an authored change and the
/// delete of any of them (`oh_family_history_touch`, migration 1394). A writer cannot skip it, and
/// one that locked a profile first fails the debug-build order check. A document's sensitivity is
/// not history: it comes from the clinical rows of the file, read live. It never decides which
/// inputs count, only whether a relative is sensitive, and each read that shows a relative
/// (`family::list`, a relative's hydration) reads it again in one statement after the facts and keeps
/// the union (`endpoint_access`), so a change during the read can only hide more.
pub struct Snapshot<'c> {
    conn: SnapshotConn<'c>,
    households: Vec<Uuid>,
    heads: Option<Vec<i64>>,
    tries: u8,
}

enum SnapshotConn<'c> {
    Own(sqlx::Transaction<'c, sqlx::Postgres>),
    Borrowed(&'c mut PgConnection),
}

impl<'c> Snapshot<'c> {
    pub async fn begin(conn: &'c mut PgConnection, households: &[Uuid]) -> Result<Snapshot<'c>> {
        use sqlx::Connection;
        let households = households.to_vec();
        if !conn.is_in_transaction() {
            let tx = conn.begin_with("begin isolation level repeatable read").await?;
            return Ok(Snapshot {
                conn: SnapshotConn::Own(tx),
                households,
                heads: None,
                tries: 0,
            });
        }
        let level: String = sqlx::query_scalar("select current_setting('transaction_isolation')")
            .fetch_one(&mut *conn)
            .await?;
        let mut snapshot = Snapshot {
            conn: SnapshotConn::Borrowed(conn),
            households,
            heads: None,
            tries: 0,
        };
        if level == "read committed" {
            snapshot.heads = Some(snapshot.read_heads().await?);
        }
        Ok(snapshot)
    }

    /// The connection the read's statements run on.
    pub fn conn(&mut self) -> &mut PgConnection {
        match &mut self.conn {
            SnapshotConn::Own(tx) => tx,
            SnapshotConn::Borrowed(conn) => conn,
        }
    }

    /// Whether the statements since [`Snapshot::begin`], or since the last `false`, saw one state of
    /// the family history; `false` starts the next try.
    pub async fn settled(&mut self) -> Result<bool> {
        let Some(before) = self.heads.clone() else {
            return Ok(true);
        };
        let now = self.read_heads().await?;
        if now == before {
            return Ok(true);
        }
        self.tries += 1;
        if self.tries >= SNAPSHOT_TRIES {
            return Err(Error::Lifecycle(
                "the family history kept changing during the read; try again".into(),
            ));
        }
        self.heads = Some(now);
        Ok(false)
    }

    /// End the read: commit its own transaction, if it began one.
    pub async fn finish(self) -> Result<()> {
        if let SnapshotConn::Own(tx) = self.conn {
            tx.commit().await?;
        }
        Ok(())
    }

    async fn read_heads(&mut self) -> Result<Vec<i64>> {
        let households = self.households.clone();
        Ok(sqlx::query_scalar(
            "select coalesce((select h.version from family_history_head h where h.household_id = u.id), -1)
             from unnest($1::uuid[]) with ordinality u(id, n) order by u.n",
        )
        .bind(households)
        .fetch_all(self.conn())
        .await?)
    }
}

/// The households of `ancestors`, for a [`Snapshot`] of their history.
pub async fn households_of(conn: &mut PgConnection, ancestors: &[Uuid]) -> Result<Vec<Uuid>> {
    Ok(
        sqlx::query_scalar(
            "select distinct household_id from family_ancestor where id = any($1) order by household_id",
        )
        .bind(ancestors)
        .fetch_all(conn)
        .await?,
    )
}

/// The household of `profile`, for a [`Snapshot`] of its relatives' history.
pub async fn household_of_profile(conn: &mut PgConnection, profile: Uuid) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(profile)
        .fetch_all(conn)
        .await?)
}

/// Lock the household's history head, creating it at version 0. Every transaction that adds family
/// history inputs takes this lock before any other write lock (section 5.3).
pub async fn lock_history(conn: &mut PgConnection, household: Uuid) -> Result<i64> {
    Ok(sqlx::query_scalar("select oh_history_lock($1)")
        .bind(household)
        .fetch_one(conn)
        .await?)
}

/// [`lock_history`] for the household of `profile`.
pub async fn lock_history_of_profile(conn: &mut PgConnection, profile: Uuid) -> Result<Option<Uuid>> {
    let household: Option<Uuid> = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(profile)
        .fetch_optional(&mut *conn)
        .await?;
    if let Some(h) = household {
        lock_history(conn, h).await?;
    }
    Ok(household)
}

/// The committed history version of a household, as this snapshot sees it (0 with no head).
pub async fn head_version(conn: &mut PgConnection, household: Uuid) -> Result<i64> {
    Ok(
        sqlx::query_scalar("select coalesce((select version from family_history_head where household_id = $1), 0)")
            .bind(household)
            .fetch_one(conn)
            .await?,
    )
}

/// A captured state of one household's shared history: the committed head version and the clock
/// time of the capture. A read returns it in a server-issued token; a later as-of read (the next
/// page of an MCP list) reuses it (section 5.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct History {
    pub version: i64,
    pub captured_at: DateTime<Utc>,
}

impl History {
    pub fn at(self) -> At {
        At::Version {
            version: self.version,
            captured_at: self.captured_at,
        }
    }
}

/// Capture the household's history head as this snapshot sees it.
pub async fn capture(conn: &mut PgConnection, household: Uuid) -> Result<History> {
    let (version, captured_at): (i64, DateTime<Utc>) = sqlx::query_as(
        "select coalesce((select version from family_history_head where household_id = $1), 0), clock_timestamp()",
    )
    .bind(household)
    .fetch_one(conn)
    .await?;
    Ok(History { version, captured_at })
}

/// When the revision writers stopped; a timestamp read before it reads the retained revisions.
pub async fn cutover(conn: &mut PgConnection) -> Result<DateTime<Utc>> {
    Ok(sqlx::query_scalar("select at from family_history_cutover")
        .fetch_one(conn)
        .await?)
}

/// Which state of the history a read wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum At {
    /// The latest committed state this snapshot sees.
    Current,
    /// The state at a captured history version. `captured_at` is the clock time of the capture,
    /// which only the timestamp mutant (M8) reads.
    Version { version: i64, captured_at: DateTime<Utc> },
}

/// One publication's citation: the source row and the profile it sits on.
#[derive(Debug, Clone, PartialEq)]
pub struct Cited {
    pub src_id: String,
    pub profile_id: Uuid,
    pub document_id: Uuid,
    pub seq: i64,
    pub version_key: Vec<u8>,
}

/// One authored change's attribution.
#[derive(Debug, Clone, PartialEq)]
pub struct Attribution {
    pub src_id: Option<String>,
    /// The profile the source sits on.
    pub src_profile: Option<Uuid>,
    pub change_set: Uuid,
    pub recorded_in: i64,
    /// Whether the change created the relative (`created`, or the upgrade's `baseline`): only that
    /// change cites the link's source when it names none of its own ([`hydrate`]).
    pub creation: bool,
}

/// The inputs of one ancestor, with what citations need.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Loaded {
    pub inputs: Inputs,
    pub cited: BTreeMap<Uuid, Cited>,
    pub attribution: BTreeMap<i64, Attribution>,
    pub accepted_in: BTreeMap<Uuid, i64>,
}

#[derive(sqlx::FromRow)]
struct PublicationRow {
    ancestor_id: Uuid,
    id: Uuid,
    seq: i64,
    profile_id: Uuid,
    document_id: Uuid,
    src_id: String,
    version_rank: i64,
    document_sensitive: bool,
    ns_kind: Option<String>,
    ns: Option<String>,
    patient: Option<String>,
    resource: Option<String>,
    standalone_id: Option<Uuid>,
    facts: Value,
    accepted_in: i64,
    version_key: Vec<u8>,
}

#[derive(sqlx::FromRow)]
struct AuthoredRow {
    ancestor_id: Uuid,
    seq: i64,
    unit: String,
    op: String,
    value: Option<Value>,
    chosen: Option<Value>,
    src_id: Option<String>,
    src_profile: Option<Uuid>,
    change_set: Uuid,
    recorded_in: i64,
    sensitive: bool,
    creation: bool,
}

const PUBLICATION_COLUMNS: &str = "e.ancestor_id, e.id, e.seq, e.profile_id, e.document_id, e.src_id, \
    e.version_rank, e.document_sensitive, e.ns_kind, e.ns, e.patient, e.resource, e.standalone_id, e.facts, \
    p.accepted_in, p.version_key";

/// The inputs of `ancestors` at `at`, all read in one [`Snapshot`] of their history. Ancestors
/// created after a version read have no entry.
pub async fn load(conn: &mut PgConnection, ancestors: &[Uuid], at: At) -> Result<BTreeMap<Uuid, Loaded>> {
    if ancestors.is_empty() {
        return Ok(BTreeMap::new());
    }
    let households = households_of(&mut *conn, ancestors).await?;
    let mut snapshot = Snapshot::begin(conn, &households).await?;
    loop {
        let out = load_once(snapshot.conn(), ancestors, at).await?;
        if snapshot.settled().await? {
            snapshot.finish().await?;
            return Ok(out);
        }
    }
}

async fn load_once(conn: &mut PgConnection, ancestors: &[Uuid], at: At) -> Result<BTreeMap<Uuid, Loaded>> {
    let mut out: BTreeMap<Uuid, Loaded> = BTreeMap::new();
    if ancestors.is_empty() {
        return Ok(out);
    }
    let timestamps = resolve::mutant("M8");
    let (version, captured_at) = match at {
        At::Current => (None, None),
        At::Version { version, captured_at } => (Some(version), Some(captured_at)),
    };
    // The ancestors that exist at the read: all of them now, those created by the version otherwise.
    let existing: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "select a.id, a.household_id from family_ancestor a
         left join family_history_cutover c on true
         where a.id = any($1)
           and ($2::bigint is null
                or (not $4 and a.created_in <= $2)
                or ($4 and (a.created_in = 0 or a.created_at <= $3)))",
    )
    .bind(ancestors)
    .bind(version)
    .bind(captured_at)
    .bind(timestamps)
    .fetch_all(&mut *conn)
    .await?;
    for (id, _) in &existing {
        out.insert(*id, Loaded::default());
    }
    let ids: Vec<Uuid> = existing.iter().map(|(id, _)| *id).collect();
    let households: BTreeSet<Uuid> = existing.iter().map(|(_, h)| *h).collect();
    let mut rows: Vec<PublicationRow> = Vec::new();
    match (version, captured_at) {
        (Some(_), Some(at)) if timestamps => {
            // M8: filter history by audit timestamps instead of committed versions.
            rows = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "select {PUBLICATION_COLUMNS}
                 from family_publication p
                 join family_document_placement pl
                   on pl.document_id = p.document_id and pl.generation = p.generation and pl.profile_id = p.profile_id
                 join family_source_observation o on o.id = p.observation_id
                 join family_accepted_version v on v.household_id = p.household_id and v.version_key = p.version_key
                 cross join lateral (select p.ancestor_id, p.id, p.seq, p.profile_id, p.document_id, p.src_id,
                    v.version_rank, oh_document_is_sensitive(p.document_id) as document_sensitive,
                    o.ns_kind, o.ns, o.patient, o.resource, o.standalone_id, o.facts) e
                 where p.ancestor_id = any($1) and pl.opened_at <= $2
                   and (pl.closed_at is null or $2 < pl.closed_at) and p.accepted_at <= $2"
            )))
            .bind(&ids)
            .bind(at)
            .fetch_all(&mut *conn)
            .await?;
        }
        (Some(v), _) => {
            for h in &households {
                let mut some: Vec<PublicationRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "select {PUBLICATION_COLUMNS} from family_eligible_publication_at($1, $2) e
                     join family_publication p on p.id = e.id where e.ancestor_id = any($3)"
                )))
                .bind(h)
                .bind(v)
                .bind(&ids)
                .fetch_all(&mut *conn)
                .await?;
                rows.append(&mut some);
            }
        }
        (None, _) => {
            rows = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "select {PUBLICATION_COLUMNS} from family_eligible_publication e
                 join family_publication p on p.id = e.id where e.ancestor_id = any($1)"
            )))
            .bind(&ids)
            .fetch_all(&mut *conn)
            .await?;
        }
    }
    for r in rows {
        let Some(support) = Support::of_row(
            r.ns_kind.as_deref(),
            r.ns.as_deref(),
            r.patient.as_deref(),
            r.resource.as_deref(),
            r.standalone_id,
        ) else {
            continue;
        };
        let Some(entry) = out.get_mut(&r.ancestor_id) else {
            continue;
        };
        entry.inputs.publications.push(EligiblePublication {
            id: r.id,
            support,
            version_rank: r.version_rank,
            document_sensitive: r.document_sensitive,
            facts: normalized_facts(&resolve::facts_from_json(&r.facts)),
        });
        entry.cited.insert(
            r.id,
            Cited {
                src_id: r.src_id,
                profile_id: r.profile_id,
                document_id: r.document_id,
                seq: r.seq,
                version_key: r.version_key,
            },
        );
        entry.accepted_in.insert(r.id, r.accepted_in);
    }
    let authored: Vec<AuthoredRow> = sqlx::query_as(
        "select c.ancestor_id, c.seq, c.unit, c.op, c.value, c.chosen, c.src_id, s.profile_id as src_profile,
                c.change_set, c.recorded_in, c.sensitive,
                coalesce(c.reason in ('created', 'baseline'), false) as creation
         from family_authored_change c left join src s on s.id = c.src_id
         where c.ancestor_id = any($1)
           and ($2::bigint is null or (not $4 and c.recorded_in <= $2) or ($4 and c.recorded_at <= $3))
         order by c.seq",
    )
    .bind(&ids)
    .bind(version)
    .bind(captured_at)
    .bind(timestamps)
    .fetch_all(&mut *conn)
    .await?;
    for a in authored {
        let (Ok(unit), Some(entry)) = (a.unit.parse::<Unit>(), out.get_mut(&a.ancestor_id)) else {
            continue;
        };
        let Some(op) = Op::from_row(&a.op, a.value.map(|v| normalized_value(&unit, v)), a.chosen.as_ref()) else {
            continue;
        };
        entry.inputs.authored.push(AuthoredChange {
            seq: a.seq,
            unit,
            op,
            sensitive: a.sensitive,
        });
        entry.attribution.insert(
            a.seq,
            Attribution {
                src_id: a.src_id,
                src_profile: a.src_profile,
                change_set: a.change_set,
                recorded_in: a.recorded_in,
                creation: a.creation,
            },
        );
    }
    Ok(out)
}

/// A unit value in one canonical form, whoever wrote it: a condition as the typed condition
/// serializes, a date unit with its keys in one order.
pub fn normalized_value(unit: &Unit, value: Value) -> Value {
    match unit {
        Unit::Condition(_) => serde_json::from_value::<FamilyCondition>(value.clone())
            .ok()
            .and_then(|c| serde_json::to_value(c).ok())
            .unwrap_or(value),
        Unit::Born | Unit::Death => match value {
            Value::Object(m) => {
                let mut sorted = serde_json::Map::new();
                for k in ["date", "precision", "year", "age"] {
                    if let Some(v) = m.get(k).filter(|v| !v.is_null()) {
                        sorted.insert(k.into(), v.clone());
                    }
                }
                Value::Object(sorted)
            }
            other => other,
        },
        _ => value,
    }
}

pub fn normalized_facts(facts: &Facts) -> Facts {
    facts
        .iter()
        .map(|(u, v)| (u.clone(), normalized_value(u, v.clone())))
        .collect()
}

/// The current inputs of `ancestors`, resolved.
pub async fn current(conn: &mut PgConnection, ancestors: &[Uuid]) -> Result<BTreeMap<Uuid, (Resolved, Loaded)>> {
    resolved_at(conn, ancestors, At::Current).await
}

/// The inputs of `ancestors` at `at`, resolved. An ancestor created after `at` is absent.
pub async fn resolved_at(
    conn: &mut PgConnection,
    ancestors: &[Uuid],
    at: At,
) -> Result<BTreeMap<Uuid, (Resolved, Loaded)>> {
    Ok(load(conn, ancestors, at)
        .await?
        .into_iter()
        .map(|(id, loaded)| (id, (resolve::resolve(&loaded.inputs), loaded)))
        .collect())
}

/// Fill shared relative `member` from its resolved ancestor, and its citation ([`citation_of`]).
pub fn hydrate(member: &mut Member, resolved: &Resolved, loaded: &Loaded) {
    resolve::apply_facts(member, &resolved.facts, &resolved.condition_order);
    member.ancestor_revision = Some(resolved.token());
    member.shared_sensitive = resolved.sensitive;
    member.revision_citation = citation_of(member.profile_id, resolved, loaded);
}

/// The citation of a shared relative of `profile` from the inputs that support its displayed facts
/// (`resolved.provenance`). Includes a citation only when one visible source supports all displayed
/// facts; if multiple sources contribute, any supporting source is on another profile, or a fact
/// came from an unsourced conflict decision, omits the citation (`Restricted`).
fn citation_of(profile: Uuid, resolved: &Resolved, loaded: &Loaded) -> RevisionCitation {
    if resolved.provenance.is_empty() {
        return RevisionCitation::LinkSource;
    }
    let mut sources: BTreeSet<String> = BTreeSet::new();
    let mut link_source = false;
    for prov in resolved.provenance.values() {
        match prov {
            resolve::Provenance::Authored { seq } => match loaded.attribution.get(seq) {
                Some(a) => match (&a.src_id, a.src_profile, a.creation) {
                    (Some(src), Some(p), _) if p == profile => {
                        sources.insert(src.clone());
                    }
                    (None, _, true) => link_source = true,
                    _ => return RevisionCitation::Restricted,
                },
                None => return RevisionCitation::Restricted,
            },
            resolve::Provenance::Sources(pubs) => {
                if pubs.is_empty() {
                    return RevisionCitation::Restricted;
                }
                for pub_id in pubs {
                    match loaded.cited.get(pub_id) {
                        Some(c) if c.profile_id == profile => {
                            sources.insert(c.src_id.clone());
                        }
                        _ => return RevisionCitation::Restricted,
                    }
                }
            }
        }
    }
    let mut iter = sources.into_iter();
    match (iter.next(), iter.next(), link_source) {
        (Some(src), None, false) => RevisionCitation::Available(src),
        (None, None, true) => RevisionCitation::LinkSource,
        _ => RevisionCitation::Restricted,
    }
}

/// Whether the link `member` is visible now: a manual link until it is unlinked, a file link while
/// an eligible publication on its profile names its ancestor.
pub async fn link_visible(conn: &mut PgConnection, member: Uuid) -> Result<bool> {
    Ok(
        sqlx::query_scalar("select exists (select 1 from family_link_visible where member_id = $1)")
            .bind(member)
            .fetch_one(conn)
            .await?,
    )
}

/// Whether shared relative `m` (a `family_member` row aliased `m`) reads as available: its profile
/// has a visible link to its ancestor, and a current row is that link itself. An older version reads
/// through its visible successor. The one rule for the direct family read ([`endpoint_access`]) and a
/// note's links ([`super::gate::linked`]), and a pedigree edge's source ([`endpoint_visible_of`]).
pub(crate) const ENDPOINT_VISIBLE: &str = "exists (select 1 from family_link_visible v \
     where v.profile_id = m.profile_id and v.ancestor_id = m.ancestor_id \
       and (m.status <> 'current' or v.member_id = m.id))";

/// [`ENDPOINT_VISIBLE`] for the relative whose id is the SQL expression `member` (`f.id`), for a
/// query outside the family module: an older version of a shared link reads as available while its
/// profile has a visible link to the same ancestor (#328 review round 14).
pub fn endpoint_visible_of(member: &str) -> String {
    format!("exists (select 1 from family_member m where m.id = {member} and {ENDPOINT_VISIBLE})")
}

/// Whether shared row `member` shows on its profile now, and whether its ancestor is sensitive now,
/// read in one statement so both come from one snapshot (#305 review round 2, finding 10). A current
/// row needs its own visible link; an older version of a link (superseded, say) needs a visible
/// link of the same profile to the same ancestor, so an endpoint the profile unlinked, or whose last
/// file left, shows nothing, as a missing one (finding 8). A row that is not shared is (false, true).
pub async fn endpoint_access(conn: &mut PgConnection, member: Uuid) -> Result<(bool, bool)> {
    Ok(endpoint_access_many(conn, &[member])
        .await?
        .remove(&member)
        .unwrap_or((false, true)))
}

/// [`endpoint_access`] of many shared relatives in one statement, keyed by member id; a member that is
/// not a shared relative is absent.
pub async fn endpoint_access_many(
    conn: &mut PgConnection,
    members: &[Uuid],
) -> Result<std::collections::HashMap<Uuid, (bool, bool)>> {
    if members.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let sql = format!(
        "select m.id, {ENDPOINT_VISIBLE}, coalesce(s.sensitive, true)
         from family_member m
         join profile p on p.id = m.profile_id
         left join family_ancestor a on a.id = m.ancestor_id and a.household_id = p.household_id
         left join family_ancestor_sensitive s on s.ancestor_id = a.id
         where m.id = any($1) and m.ancestor_id is not null"
    );
    let rows: Vec<(Uuid, bool, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(members)
        .fetch_all(conn)
        .await?;
    Ok(rows.into_iter().map(|(id, v, s)| (id, (v, s))).collect())
}

/// Whether the link `member` was visible at captured history `h`: the link began at or before
/// `h.version` (`family_member.linked_in`), and a file link had an eligible publication on its
/// profile naming its ancestor then. An as-of read needs this and [`link_visible`] now, so a link
/// that committed after the capture, or a file link restored since, never shows on an older page
/// (#305 review, finding 17).
pub async fn link_visible_at(conn: &mut PgConnection, member: Uuid, h: History) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select exists (
             select 1 from family_member m join profile p on p.id = m.profile_id
             where m.id = $1 and m.ancestor_id is not null and m.linked_in <= $2
               and (m.unlinked_in is null or $2 < m.unlinked_in)
               and ((m.link_kind = 'manual' and m.manual_in <= $2)
                    or exists (select 1 from family_eligible_publication_at(p.household_id, $2) e
                               where e.profile_id = m.profile_id and e.ancestor_id = m.ancestor_id)))",
    )
    .bind(member)
    .bind(h.version)
    .fetch_one(conn)
    .await?)
}

/// Who wrote a change set, and why.
#[derive(Debug, Clone, Default)]
pub struct ChangeSet<'a> {
    pub actor: Option<Uuid>,
    pub src_id: Option<&'a str>,
    pub source_member: Option<Uuid>,
    pub review_item: Option<Uuid>,
    pub reason: Option<&'a str>,
    /// Marks every authored op in this change set as carrying a generic restriction without
    /// inventing a clinical sensitivity category.
    pub sensitive: bool,
}

/// Write `ops` for `ancestor` as one change set. The caller holds the history head and the
/// ancestor lock. Returns the change set id.
pub async fn author(conn: &mut PgConnection, ancestor: Uuid, set: &ChangeSet<'_>, ops: &[(Unit, Op)]) -> Result<Uuid> {
    let change_set = Uuid::new_v4();
    // every writer of an authored value goes through here: a value only sensitive support states
    // is marked from the current inputs, so it keeps the ancestor sensitive (finding 3)
    let inputs = load(&mut *conn, &[ancestor], At::Current)
        .await?
        .remove(&ancestor)
        .map(|l| l.inputs)
        .unwrap_or_default();
    for (unit, op) in ops {
        let op = match op {
            Op::Set(v) => Op::Set(normalized_value(unit, v.clone())),
            other => other.clone(),
        };
        let sensitive = set.sensitive || resolve::authored_sensitive(&inputs, unit, &op);
        let (value, chosen) = match &op {
            Op::Set(v) => (Some(v.clone()), None),
            Op::Choose(s) => (None, Some(s.to_json())),
            Op::Clear | Op::Release => (None, None),
        };
        sqlx::query(
            "insert into family_authored_change
                (ancestor_id, change_set, actor_id, reason, src_id, source_member_id, review_item_id, unit, op, value,
                 chosen, sensitive)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(ancestor)
        .bind(change_set)
        .bind(set.actor)
        .bind(set.reason)
        .bind(set.src_id)
        .bind(set.source_member)
        .bind(set.review_item)
        .bind(unit.to_string())
        .bind(op.name())
        .bind(value)
        .bind(chosen)
        .bind(sensitive)
        .execute(&mut *conn)
        .await?;
    }
    Ok(change_set)
}

/// The operations that turn the resolved `current` facts into `wanted` (in entry order): a `set`
/// for each unit whose value changes, a `clear` for each unit that empties. Sensitivity only grows.
pub fn diff(current: &Facts, wanted: &[(Unit, Value)]) -> Result<Vec<(Unit, Op)>> {
    let current = normalized_facts(current);
    let wanted: Vec<(Unit, Value)> = wanted
        .iter()
        .map(|(u, v)| (u.clone(), normalized_value(u, v.clone())))
        .collect();
    let mut ops = Vec::new();
    let tags = |v: Option<&Value>| -> BTreeSet<String> {
        v.and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    };
    let now_tags = tags(current.get(&Unit::Sensitivity));
    let then_tags = tags(wanted.iter().find(|(u, _)| *u == Unit::Sensitivity).map(|(_, v)| v));
    if !now_tags.is_subset(&then_tags) {
        return Err(Error::Invalid(
            "sensitivity: a shared relative's sensitivity labels cannot be removed".into(),
        ));
    }
    for (unit, value) in &wanted {
        if *unit == Unit::Sensitivity {
            let added: BTreeSet<&String> = then_tags.difference(&now_tags).collect();
            if !added.is_empty() {
                ops.push((unit.clone(), Op::Set(serde_json::json!(added))));
            }
        } else if current.get(unit) != Some(value) {
            ops.push((unit.clone(), Op::Set(value.clone())));
        }
    }
    for unit in current.keys() {
        if *unit != Unit::Sensitivity && !wanted.iter().any(|(u, _)| u == unit) {
            ops.push((unit.clone(), Op::Clear));
        }
    }
    Ok(ops)
}

/// The facts a provenance entry names, for citations.
pub fn sources(resolved: &Resolved) -> BTreeSet<Uuid> {
    resolved
        .provenance
        .values()
        .filter_map(|p| match p {
            Provenance::Sources(ids) => Some(ids.iter().copied()),
            Provenance::Authored { .. } => None,
        })
        .flatten()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Which source a shared relative's facts name, for every kind of newest input (#328 review round
    /// 15): only the change that created the relative falls back to the link's source; a later
    /// change with no source of its own (a conflict decision) names none.
    #[test]
    fn only_the_creation_cites_the_link_and_a_sourceless_decision_cites_nothing() {
        let (profile, other) = (Uuid::new_v4(), Uuid::new_v4());
        let authored = |src: Option<&str>, src_profile: Option<Uuid>, creation: bool, recorded_in: i64| Attribution {
            src_id: src.map(str::to_string),
            src_profile,
            change_set: Uuid::new_v4(),
            recorded_in,
            creation,
        };
        let publication = Uuid::new_v4();
        let older_reupload = Uuid::new_v4();
        let file = |loaded: &mut Loaded, id: Uuid, src: &str, accepted_in: i64, on: Uuid| {
            loaded.cited.insert(
                id,
                Cited {
                    src_id: src.into(),
                    profile_id: on,
                    document_id: Uuid::new_v4(),
                    seq: 1,
                    version_key: Vec::new(),
                },
            );
            loaded.accepted_in.insert(id, accepted_in);
        };
        let resolved_with = |entries: &[(Unit, resolve::Provenance)]| {
            let mut r = resolve::resolve(&resolve::Inputs::default());
            for (u, p) in entries {
                r.provenance.insert(u.clone(), p.clone());
            }
            r
        };
        let mut wrong = Vec::new();
        let mut case = |name: &str, resolved: Resolved, loaded: Loaded, want: RevisionCitation| {
            let got = citation_of(profile, &resolved, &loaded);
            if got != want {
                wrong.push(format!("{name}: {got:?}, want {want:?}"));
            }
        };
        case(
            "nothing",
            resolved_with(&[]),
            Loaded::default(),
            RevisionCitation::LinkSource,
        );
        let mut l = Loaded::default();
        l.attribution.insert(1, authored(None, None, true, 1));
        case(
            "the creation",
            resolved_with(&[(Unit::Death, resolve::Provenance::Authored { seq: 1 })]),
            l,
            RevisionCitation::LinkSource,
        );
        let mut l = Loaded::default();
        file(&mut l, publication, "src:file", 1, profile);
        l.attribution.insert(2, authored(None, None, false, 2));
        case(
            "a conflict decision after the file",
            resolved_with(&[(Unit::Death, resolve::Provenance::Authored { seq: 2 })]),
            l,
            RevisionCitation::Restricted,
        );
        let mut l = Loaded::default();
        l.attribution.insert(1, authored(None, None, true, 1));
        l.attribution.insert(2, authored(None, None, false, 2));
        case(
            "a conflict decision after the creation",
            resolved_with(&[(Unit::Death, resolve::Provenance::Authored { seq: 2 })]),
            l,
            RevisionCitation::Restricted,
        );
        let mut l = Loaded::default();
        l.attribution
            .insert(1, authored(Some("src:review"), Some(profile), false, 1));
        case(
            "a sourced change here",
            resolved_with(&[(Unit::Death, resolve::Provenance::Authored { seq: 1 })]),
            l,
            RevisionCitation::Available("src:review".into()),
        );
        let mut l = Loaded::default();
        l.attribution
            .insert(1, authored(Some("src:elsewhere"), Some(other), false, 1));
        case(
            "a sourced change elsewhere",
            resolved_with(&[(Unit::Death, resolve::Provenance::Authored { seq: 1 })]),
            l,
            RevisionCitation::Restricted,
        );
        let mut l = Loaded::default();
        file(&mut l, publication, "src:v2", 1, profile);
        file(&mut l, older_reupload, "src:v1-reupload", 99, profile);
        case(
            "re-uploaded older version with newer acceptance does not override resolved provenance",
            resolved_with(&[(Unit::Death, resolve::Provenance::Sources(vec![publication]))]),
            l,
            RevisionCitation::Available("src:v2".into()),
        );
        let mut l = Loaded::default();
        file(&mut l, publication, "src:file1", 1, profile);
        file(&mut l, older_reupload, "src:file2", 2, profile);
        case(
            "multiple distinct files supporting displayed facts omit citation",
            resolved_with(&[
                (Unit::Born, resolve::Provenance::Sources(vec![publication])),
                (Unit::Death, resolve::Provenance::Sources(vec![older_reupload])),
            ]),
            l,
            RevisionCitation::Restricted,
        );
        let mut l = Loaded::default();
        file(&mut l, publication, "src:file", 1, other);
        case(
            "a file elsewhere",
            resolved_with(&[(Unit::Death, resolve::Provenance::Sources(vec![publication]))]),
            l,
            RevisionCitation::Restricted,
        );
        let mut l = Loaded::default();
        l.attribution
            .insert(1, authored(Some("src:create"), Some(profile), true, 1));
        case(
            "creation-only with explicit source stays citable",
            resolved_with(&[(Unit::Death, resolve::Provenance::Authored { seq: 1 })]),
            l,
            RevisionCitation::Available("src:create".into()),
        );
        let mut l = Loaded::default();
        l.attribution
            .insert(1, authored(Some("src:create"), Some(profile), true, 1));
        l.attribution
            .insert(2, authored(Some("src:edit"), Some(profile), false, 2));
        case(
            "mixed sourced creation and later edit omit citation",
            resolved_with(&[
                (Unit::Death, resolve::Provenance::Authored { seq: 1 }),
                (Unit::Notes, resolve::Provenance::Authored { seq: 2 }),
            ]),
            l,
            RevisionCitation::Restricted,
        );
        let mut l = Loaded::default();
        l.attribution.insert(1, authored(None, None, true, 1));
        file(&mut l, publication, "src:file", 2, profile);
        case(
            "mixed unsourced creation and later file omit citation",
            resolved_with(&[
                (Unit::Death, resolve::Provenance::Authored { seq: 1 }),
                (Unit::Notes, resolve::Provenance::Sources(vec![publication])),
            ]),
            l,
            RevisionCitation::Restricted,
        );
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}
