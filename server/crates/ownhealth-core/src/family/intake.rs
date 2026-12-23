//! Relatives from files: frozen observations, placements, publications and the review of
//! changes to a shared ancestor (`docs/design/shared-ancestor-sources.md`, sections 5.5 to 6).
//!
//! The importer stores every FamilyMemberHistory it maps as an observation ([`store`]), then
//! [`route`]s it: an open binding of its stream on the profile, or the shared-ancestor tag on a
//! deceased relative, sends it to the shared path; anything else takes the v1.0.4 local path. On
//! the shared path a file only adds a publication, and only when the comparison of section 5.7
//! shows that the ancestor's facts, conflicts and withheld values stay the same; any other change
//! waits for a person in a review item ([`accept`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::resolve::{self, EligiblePublication, Facts, NsKind, Op, Provenance, Resolved, Support, Unit};
use super::{FamilyEdge, MemberIn, ancestors, shared};
use crate::acceptance::Check;
use crate::error::{Error, Result};
use crate::provenance::{SrcIn, SrcRef, ensure_src};
use crate::review::{self, ReviewItem, ReviewItemIn};

/// The review item kinds of this flow (section 6).
pub const LINK: &str = "family_link";
pub const CHANGE: &str = "family_change";
pub const CONFLICT: &str = "family_conflict";
pub const ADOPT: &str = "family_adopt";

const VERSION_PURPOSE: &[u8] = b"ownhealth family version rank v1";

static VERSION_SECRET: OnceLock<Zeroizing<[u8; 32]>> = OnceLock::new();

/// Derive the version-rank secret from the key-encryption key once, at start.
pub fn install_version_secret(kek: &crate::keys::Kek) {
    let _ = VERSION_SECRET.set(kek.derive(VERSION_PURPOSE));
}

/// The household's HMAC key for version keys: derived from the KEK with this purpose and the
/// household id. A store without a KEK (tests, plain blobs) uses a fixed root.
fn household_key(household: Uuid) -> Zeroizing<[u8; 32]> {
    let fallback;
    let root: &[u8] = match VERSION_SECRET.get() {
        Some(secret) => &secret[..],
        None => {
            fallback = Sha256::digest(b"ownhealth family version rank v1 (no kek)");
            &fallback[..]
        }
    };
    let mut info = VERSION_PURPOSE.to_vec();
    info.extend_from_slice(household.as_bytes());
    crate::keys::derive_key(root, &info)
}

/// HMAC-SHA-256 over the canonical encoding of (support, source version, content hash).
pub fn version_key(household: Uuid, support: &Support, source_version: Option<&str>, content: &[u8; 32]) -> Vec<u8> {
    let source_version = if resolve::mutant("M7") { None } else { source_version };
    let encoded = resolve::canonical(&json!([support.to_json(), source_version, hex::encode(content)]));
    crate::keys::mac32(&household_key(household)[..], &[encoded.as_bytes()]).to_vec()
}

/// The FHIR meta keys a server restamps; the content hash leaves them out (section 5.2).
const SERVER_META: [&str; 3] = ["versionId", "lastUpdated", "source"];

/// sha256 of the canonical resource without `meta.versionId`, `meta.lastUpdated` and `meta.source`,
/// and without `meta` when nothing else is left in it: a server that only restamps a resource that
/// had no `meta` keeps its hash (#305 review round 4). Tags and security labels still count.
pub fn content_sha256(resource: &Value) -> [u8; 32] {
    let mut r = resource.clone();
    let emptied = match r.get_mut("meta").and_then(Value::as_object_mut) {
        Some(meta) => {
            for k in SERVER_META {
                meta.shift_remove(k);
            }
            meta.is_empty()
        }
        None => false,
    };
    if emptied && let Some(o) = r.as_object_mut() {
        o.shift_remove("meta");
    }
    Sha256::digest(resolve::canonical(&r).as_bytes()).into()
}

/// The longest stream part or tag code a lookup index holds, in bytes. A B-tree entry must fit in
/// about a third of a page (2,704 bytes), and an index holds three parts with the household and the
/// version key. A longer value would make the observation's insert fail and roll back the whole
/// import, so a stream with a longer part stands alone and a longer tag is no tag (#305 review,
/// finding 13). An OwnHealth export's tag is an ancestor id, far below this.
pub const MAX_INDEXED_BYTES: usize = 512;

/// The code of the resource's shared-ancestor tag, if it carries one that an index can hold.
pub fn tag_code(resource: &Value) -> Option<String> {
    resource
        .pointer("/meta/tag")
        .and_then(Value::as_array)?
        .iter()
        .find(|t| t.get("system").and_then(Value::as_str) == Some(ancestors::FHIR_TAG))
        .and_then(|t| t.get("code").and_then(Value::as_str))
        .map(str::trim)
        .filter(|c| !c.is_empty() && c.len() <= MAX_INDEXED_BYTES)
        .map(str::to_string)
}

/// The identity of one resource across files and versions (section 5.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stream {
    pub kind: NsKind,
    pub ns: String,
    pub patient: String,
    pub resource: String,
}

impl Stream {
    /// All four parts, or none: a missing part, or one longer than [`MAX_INDEXED_BYTES`], leaves the
    /// observation standalone.
    pub fn new(kind: NsKind, ns: Option<&str>, patient: Option<&str>, resource: Option<&str>) -> Option<Stream> {
        let part = |s: Option<&str>| {
            s.map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= MAX_INDEXED_BYTES)
                .map(str::to_string)
        };
        Some(Stream {
            kind,
            ns: part(ns)?,
            patient: part(patient)?,
            resource: part(resource)?,
        })
    }

    fn support(&self) -> Support {
        Support::Stream {
            kind: self.kind,
            ns: self.ns.clone(),
            patient: if resolve::mutant("M2") {
                String::new()
            } else {
                self.patient.clone()
            },
            resource: self.resource.clone(),
        }
    }
}

/// One FamilyMemberHistory as a file holds it, mapped.
pub struct Receipt<'a> {
    pub household: Uuid,
    pub document: Uuid,
    /// Where the entry sits in the file: `{bundle_key}{json pointer}`.
    pub locator: String,
    pub stream: Option<Stream>,
    pub resource: &'a Value,
    pub member: &'a MemberIn,
    /// The relative belongs to the Patient the file is about, or the file names no one: a person's
    /// placement of the file stands in for the identity check of this relative alone, on import and
    /// on every later move or copy ([`Observation::file_patient`]).
    pub file_patient: bool,
}

/// A stored observation.
#[derive(Debug, Clone)]
pub struct Observation {
    pub id: Uuid,
    pub household: Uuid,
    pub document: Uuid,
    pub support: Support,
    pub version_key: Vec<u8>,
    pub facts: Facts,
    pub relationship: String,
    pub deceased: bool,
    pub tagged: Option<String>,
    pub received: Value,
    /// Stored by an earlier import of this document.
    pub replay: bool,
    /// What the import found ([`Receipt::file_patient`]), kept so a move or a copy vouches for the
    /// same relatives the import did (#328 review round 14).
    pub file_patient: bool,
}

impl Observation {
    /// Whether a person's placement of the file on `placed` stands in for this relative's identity
    /// check: only for a relative of the Patient the file is about. The one rule for an import, a
    /// move and a copy (design section 5.6, step 0).
    pub fn placement_vouches(&self, placed: bool) -> bool {
        placed && self.file_patient
    }
}

impl Observation {
    /// The local relative this observation is on `profile`, with every field it carries, conditions
    /// included: the one candidate a moved or copied file queues and a keep-local decision adds
    /// (#305 review round 2, finding 7). The frozen facts keep one unit per condition, in the
    /// resolver's order.
    pub fn local_member(&self, profile: Uuid) -> MemberIn {
        let order: Vec<Unit> = self
            .facts
            .keys()
            .filter(|u| matches!(u, Unit::Condition(_)))
            .cloned()
            .collect();
        let mut member = resolve::member_in_of(profile, &self.relationship, &self.facts, &order);
        member.deceased = self.deceased;
        // a file's generic restriction stays on the local relative it becomes (#305 review round 5)
        member.restricted = super::restricted(&self.received);
        // the importer's rules come back with the facts, so a moved file's relative is checked as
        // its import was (#328 review round 15)
        member.read_from_file()
    }
}

/// Record that a person placed `document` on `profile` (a move or an identity decision): the
/// person stands in for the importer's identity check on the shared route of that profile (design
/// section 6, step 0), so a moved file's relatives are asked about or published there instead of
/// waiting in local review for an identity the person already decided (#305 review round 2,
/// finding 7). A later move overwrites it.
pub async fn mark_placed(conn: &mut PgConnection, document: Uuid, profile: Uuid) -> Result<()> {
    sqlx::query("update document set flags = flags || jsonb_build_object('placed_on', $2::text) where id = $1")
        .bind(document)
        .bind(profile)
        .execute(conn)
        .await?;
    Ok(())
}

/// Whether a person placed `document` on `profile` ([`mark_placed`]).
pub async fn placed_on(conn: &mut PgConnection, document: Uuid, profile: Uuid) -> Result<bool> {
    Ok(
        sqlx::query_scalar("select coalesce(flags->>'placed_on' = $2::text, false) from document where id = $1")
            .bind(document)
            .bind(profile)
            .fetch_optional(conn)
            .await?
            .unwrap_or(false),
    )
}

#[derive(sqlx::FromRow)]
struct ObservationRow {
    id: Uuid,
    household_id: Uuid,
    document_id: Uuid,
    ns_kind: Option<String>,
    ns: Option<String>,
    patient: Option<String>,
    resource: Option<String>,
    standalone_id: Option<Uuid>,
    version_key: Vec<u8>,
    facts: Value,
    relationship: String,
    deceased: bool,
    tagged_ancestor: Option<String>,
    received: Value,
    file_patient: bool,
}

const OBSERVATION_COLUMNS: &str = "id, household_id, document_id, ns_kind, ns, patient, resource, standalone_id, \
    version_key, facts, relationship, deceased, tagged_ancestor, received, file_patient";

impl ObservationRow {
    fn into_observation(self, replay: bool) -> Result<Observation> {
        let support = Support::of_row(
            self.ns_kind.as_deref(),
            self.ns.as_deref(),
            self.patient.as_deref(),
            self.resource.as_deref(),
            self.standalone_id,
        )
        .ok_or_else(|| Error::Invalid("an observation without support".into()))?;
        Ok(Observation {
            id: self.id,
            household: self.household_id,
            document: self.document_id,
            support,
            version_key: self.version_key,
            facts: shared::normalized_facts(&resolve::facts_from_json(&self.facts)),
            relationship: self.relationship,
            deceased: self.deceased,
            tagged: self.tagged_ancestor,
            received: self.received,
            replay,
            file_patient: self.file_patient,
        })
    }
}

/// One observation by id.
pub async fn observation(conn: &mut PgConnection, id: Uuid) -> Result<Option<Observation>> {
    let row: Option<ObservationRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {OBSERVATION_COLUMNS} from family_source_observation where id = $1"
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|r| r.into_observation(true)).transpose()
}

/// Freeze what the file said, once per document and entry. A replay returns the stored row.
pub async fn store(conn: &mut PgConnection, r: &Receipt<'_>) -> Result<Observation> {
    let content = content_sha256(r.resource);
    let source_version = r
        .stream
        .as_ref()
        .and(r.resource.pointer("/meta/versionId").and_then(Value::as_str))
        .filter(|v| !v.is_empty());
    let standalone = r.stream.is_none().then(Uuid::new_v4);
    let support = match (&r.stream, standalone) {
        (Some(s), _) => s.support(),
        (None, Some(id)) => Support::Standalone(id),
        (None, None) => unreachable!("a standalone observation has an id"),
    };
    let key = version_key(r.household, &support, source_version, &content);
    let facts = shared::normalized_facts(&resolve::facts_of(r.member));
    let stream = r.stream.as_ref();
    // the locator is unique per document: a file's own long Bundle.id must not overflow that index
    let locator = indexable_locator(&r.locator);
    let inserted: Option<ObservationRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "insert into family_source_observation
            (household_id, document_id, entry_locator, ns_kind, ns, patient, resource, source_version, standalone_id,
             content_sha256, version_key, received, facts, relationship, deceased, tagged_ancestor, file_patient)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
         on conflict (document_id, entry_locator) do nothing
         returning {OBSERVATION_COLUMNS}"
    )))
    .bind(r.household)
    .bind(r.document)
    .bind(&locator)
    .bind(stream.map(|s| s.kind.as_str()))
    .bind(stream.map(|s| s.ns.as_str()))
    .bind(stream.map(|s| match &support {
        Support::Stream { patient, .. } => patient.clone(),
        Support::Standalone(_) => s.patient.clone(),
    }))
    .bind(stream.map(|s| s.resource.as_str()))
    .bind(source_version)
    .bind(standalone)
    .bind(&content[..])
    .bind(&key)
    .bind(r.resource)
    .bind(resolve::facts_to_json(&facts))
    .bind(&r.member.relationship)
    .bind(r.member.deceased)
    .bind(tag_code(r.resource))
    .bind(r.file_patient)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(row) = inserted {
        return row.into_observation(false);
    }
    let row: ObservationRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {OBSERVATION_COLUMNS} from family_source_observation where document_id = $1 and entry_locator = $2"
    )))
    .bind(r.document)
    .bind(&locator)
    .fetch_one(&mut *conn)
    .await?;
    row.into_observation(true)
}

/// `locator` as the observation stores it: as is, or its sha256 when it is longer than an index
/// entry may be. The same entry always gets the same locator, so a replay still finds its row.
fn indexable_locator(locator: &str) -> String {
    if locator.len() <= MAX_INDEXED_BYTES {
        locator.to_string()
    } else {
        format!("sha256:{}", hex::encode(Sha256::digest(locator.as_bytes())))
    }
}

// ------------------------------------------------------------------ placements ----

/// The open placement of `document` on `profile`, opened now if the document has none there. A
/// placement open on another profile closes as moved. The caller holds the history head.
pub async fn placement(conn: &mut PgConnection, document: Uuid, profile: Uuid, actor: Option<Uuid>) -> Result<i32> {
    let open: Option<(i32, Uuid)> = sqlx::query_as(
        "select generation, profile_id from family_document_placement where document_id = $1 and closed_in is null",
    )
    .bind(document)
    .fetch_optional(&mut *conn)
    .await?;
    match open {
        Some((generation, on)) if on == profile => return Ok(generation),
        Some(_) => {
            close(&mut *conn, document, "moved").await?;
        }
        None => {}
    }
    Ok(sqlx::query_scalar(
        "insert into family_document_placement (document_id, generation, household_id, profile_id, opened_by)
         select $1, coalesce((select max(generation) from family_document_placement where document_id = $1), 0) + 1,
                d.household_id, $2, $3
         from document d where d.id = $1
         returning generation",
    )
    .bind(document)
    .bind(profile)
    .bind(actor)
    .fetch_one(&mut *conn)
    .await?)
}

/// The shared relatives `document` publishes through its open placement, with their household:
/// read before [`close`], so the caller can check them for conflicts once the file stops counting.
pub async fn fed_ancestors(conn: &mut PgConnection, document: Uuid) -> Result<Vec<(Uuid, Uuid)>> {
    Ok(sqlx::query_as(
        "select distinct p.household_id, p.ancestor_id from family_publication p
         join family_document_placement pl on pl.document_id = p.document_id and pl.generation = p.generation
         where p.document_id = $1 and pl.closed_in is null",
    )
    .bind(document)
    .fetch_all(conn)
    .await?)
}

/// [`flag_conflicts`] for each `(household, ancestor)` of [`fed_ancestors`].
pub async fn flag_fed(conn: &mut PgConnection, fed: &[(Uuid, Uuid)]) -> Result<()> {
    for (household, ancestor) in fed {
        flag_conflicts(&mut *conn, *household, &[*ancestor]).await?;
    }
    Ok(())
}

/// Close the open placement of `document` (`moved` or `retracted`), if it has one. The caller
/// holds the history head.
pub async fn close(conn: &mut PgConnection, document: Uuid, reason: &str) -> Result<bool> {
    Ok(sqlx::query(
        "update family_document_placement set close_reason = $2 where document_id = $1 and closed_in is null",
    )
    .bind(document)
    .bind(reason)
    .execute(conn)
    .await?
    .rows_affected()
        > 0)
}

/// A document `d` that fed the shared path: it has had a placement, or a relative linked to a shared
/// ancestor cites it. A move or a retraction of such a document writes history (a retraction ends its
/// links), so it takes the history head first.
const FEEDS_SHARED: &str = "(exists (select 1 from family_document_placement p where p.document_id = d.id)
     or exists (select 1 from family_member m join src s on s.id = m.src_id
                where s.document_id = d.id and m.ancestor_id is not null))";

/// Whether `document` fed the shared path ([`FEEDS_SHARED`]): a document that never did needs no
/// history lock to move or retract.
pub async fn tracked(conn: &mut PgConnection, document: Uuid) -> Result<bool> {
    let sql = format!("select exists (select 1 from document d where d.id = $1 and {FEEDS_SHARED})");
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(document)
        .fetch_one(conn)
        .await?)
}

/// Lock the history head of `document`'s household when the document fed the shared path
/// ([`tracked`]), before a move or a retraction locks anything else. Returns whether it did. A first
/// family import can commit placements after this check: a caller that took no head checks [`tracked`]
/// again once it holds the profile, and starts over with the head first when the answer changed
/// (#305 review round 2, finding 6).
pub async fn lock_for_document_event(conn: &mut PgConnection, document: Uuid) -> Result<bool> {
    let sql = format!("select d.household_id from document d where d.id = $1 and {FEEDS_SHARED}");
    let household: Option<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(document)
        .fetch_optional(&mut *conn)
        .await?;
    match household {
        Some(h) => {
            shared::lock_history(conn, h).await?;
            Ok(true)
        }
        None => {
            #[cfg(any(test, feature = "testing"))]
            crate::testing::checkpoint("family.document_event.untracked", document).await;
            Ok(false)
        }
    }
}

// --------------------------------------------------------------------- routing ----

/// What the importer does with an observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Routed {
    /// The v1.0.4 local path runs. `adopt` names a shared ancestor that looks like the same person.
    Local { adopt: Option<Uuid> },
    /// Published on this ancestor; `created` when the import made the ancestor.
    Published { ancestor: Uuid, created: bool },
    /// A review item waits for a person.
    Queued(Uuid),
    /// This placement already holds the observation's publication or review decision.
    Replay,
}

/// The facts a comparison may read: an import reads the files of its own profile, an approver the
/// files they can open; both read a publication whose version key equals the one being published,
/// which only adds a citation (section 5.7).
struct Access<'a> {
    profile: Uuid,
    keys: &'a [Vec<u8>],
    /// Documents the approver can open, for an approval; None for an import.
    opens: Option<&'a BTreeSet<Uuid>>,
}

impl Access<'_> {
    fn reads(&self, cited: &shared::Cited) -> bool {
        self.keys.contains(&cited.version_key)
            || match self.opens {
                Some(opens) => opens.contains(&cited.document_id),
                None => cited.profile_id == self.profile,
            }
    }
}

/// The effect of a resolution a person sees: facts, conflict values, withheld values, and whether
/// the relative is sensitive, which decides who may read it on every profile that links it (#305
/// review round 2, finding 12).
type Effect = (Facts, Vec<(Unit, Vec<Value>)>, Vec<(Unit, Value)>, bool);

fn effect(r: &Resolved) -> Effect {
    let conflicts = r
        .conflicts
        .iter()
        .map(|c| (c.unit.clone(), c.values.iter().map(|v| v.value.clone()).collect()))
        .collect();
    let withheld = r.withheld.iter().map(|w| (w.unit.clone(), w.value.clone())).collect();
    (r.facts.clone(), conflicts, withheld, r.sensitive)
}

/// A proposed publication as the resolver sees it, with the rank it would commit with and the
/// sensitivity of its file. An import writes the file's sensitivity before any of its relatives
/// routes (`fhir::import_with`), so the file is read whole here, other entries included (#305 review
/// round 2, finding 12).
async fn proposed(conn: &mut PgConnection, obs: &Observation) -> Result<EligiblePublication> {
    let document_sensitive = crate::documents::document_is_sensitive(&mut *conn, obs.document).await?;
    let rank: Option<i64> = sqlx::query_scalar(
        "select version_rank from family_accepted_version where household_id = $1 and version_key = $2",
    )
    .bind(obs.household)
    .bind(&obs.version_key)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(EligiblePublication {
        id: Uuid::nil(),
        support: obs.support.clone(),
        // a new version commits after every rank the household holds
        version_rank: rank.unwrap_or(i64::MAX),
        document_sensitive,
        facts: obs.facts.clone(),
    })
}

/// The ancestor's current inputs, and whether the actor may read all of them.
async fn readable_inputs(
    conn: &mut PgConnection,
    ancestor: Uuid,
    access: &Access<'_>,
) -> Result<Option<(Resolved, shared::Loaded)>> {
    let mut now = shared::current(&mut *conn, &[ancestor]).await?;
    let Some((resolved, loaded)) = now.remove(&ancestor) else {
        return Ok(None);
    };
    if loaded.cited.values().all(|c| access.reads(c)) {
        Ok(Some((resolved, loaded)))
    } else {
        Ok(None)
    }
}

/// Whether adding `obs` to `ancestor` keeps every fact, conflict and withheld value (section 5.7).
async fn passes(conn: &mut PgConnection, ancestor: Uuid, obs: &Observation, profile: Uuid) -> Result<bool> {
    let keys = [obs.version_key.clone()];
    let access = Access {
        profile,
        keys: &keys,
        opens: None,
    };
    let Some((before, loaded)) = readable_inputs(&mut *conn, ancestor, &access).await? else {
        return Ok(false);
    };
    let mut inputs = loaded.inputs.clone();
    inputs.publications.push(proposed(&mut *conn, obs).await?);
    Ok(effect(&before) == effect(&resolve::resolve(&inputs)))
}

/// Whether the observation's facts agree with the ancestor's current facts on every unit it
/// supplies.
fn agrees(resolved: &Resolved, obs: &Observation) -> bool {
    obs.facts
        .iter()
        .filter(|(unit, _)| **unit != Unit::Sensitivity)
        .all(|(unit, value)| resolved.facts.get(unit) == Some(value))
}

async fn open_binding(conn: &mut PgConnection, profile: Uuid, support: &Support) -> Result<Option<Option<Uuid>>> {
    let Support::Stream {
        kind,
        ns,
        patient,
        resource,
    } = support
    else {
        return Ok(None);
    };
    let row: Option<(Option<Uuid>,)> = sqlx::query_as(
        "select ancestor_id from family_source_binding
         where profile_id = $1 and ns_kind = $2 and ns = $3 and patient = $4 and resource = $5 and retired_at is null",
    )
    .bind(profile)
    .bind(kind.as_str())
    .bind(ns)
    .bind(patient)
    .bind(resource)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|(a,)| a))
}

async fn bind(
    conn: &mut PgConnection,
    household: Uuid,
    profile: Uuid,
    support: &Support,
    ancestor: Option<Uuid>,
    actor: Option<Uuid>,
) -> Result<()> {
    let Support::Stream {
        kind,
        ns,
        patient,
        resource,
    } = support
    else {
        return Ok(());
    };
    sqlx::query(
        "insert into family_source_binding (household_id, profile_id, ns_kind, ns, patient, resource, ancestor_id, bound_by)
         values ($1, $2, $3, $4, $5, $6, $7, $8)
         on conflict (profile_id, ns_kind, ns, patient, resource) where retired_at is null do nothing",
    )
    .bind(household)
    .bind(profile)
    .bind(kind.as_str())
    .bind(ns)
    .bind(patient)
    .bind(resource)
    .bind(ancestor)
    .bind(actor)
    .execute(&mut *conn)
    .await?;
    // the stream's open binding is the one this decision means, or the decision is stale: a binding
    // another decision wrote meanwhile is never silently kept under this one's publication (#305
    // review round 2, finding 4)
    if open_binding(&mut *conn, profile, support).await? != Some(ancestor) {
        return Err(Error::Lifecycle(ancestors::SHARED_RELATIVE_CHANGED.into()));
    }
    Ok(())
}

/// Whether this placement already holds the observation's publication or a review item about it.
async fn decided(conn: &mut PgConnection, obs: Uuid, generation: i32) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select exists (select 1 from family_publication where observation_id = $1 and generation = $2)
             or exists (select 1 from review_item where kind in ('family_link', 'family_change')
                        and payload->>'observation_id' = $1::text and (payload->>'generation')::int = $2)",
    )
    .bind(obs)
    .bind(generation)
    .fetch_one(conn)
    .await?)
}

/// The profile's endpoint row for `ancestor`: (id, current, unlinked).
async fn endpoint(conn: &mut PgConnection, profile: Uuid, ancestor: Uuid) -> Result<(Option<Uuid>, bool)> {
    let current: Option<Uuid> = sqlx::query_scalar(
        "select id from family_member where profile_id = $1 and ancestor_id = $2 and status = 'current'
         and unlinked_at is null limit 1",
    )
    .bind(profile)
    .bind(ancestor)
    .fetch_optional(&mut *conn)
    .await?;
    let unlinked: bool = sqlx::query_scalar(
        "select exists (select 1 from family_member where profile_id = $1 and ancestor_id = $2 and unlinked_at is not null)",
    )
    .bind(profile)
    .bind(ancestor)
    .fetch_one(&mut *conn)
    .await?;
    Ok((current, unlinked && current.is_none()))
}

/// Who acts for an import on `profile`: its own account, else its first owner or guardian.
async fn profile_actor(conn: &mut PgConnection, profile: Uuid) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "select coalesce(p.user_id, (
            select g.user_id from profile_grant g where g.profile_id = p.id
            and g.role in ('owner', 'guardian') and not g.break_glass
            and (g.expires_at is null or g.expires_at > now())
            order by g.granted_at, g.user_id limit 1
         )) from profile p where p.id = $1",
    )
    .bind(profile)
    .fetch_one(conn)
    .await?)
}

/// A file endpoint for (profile, ancestor), unless one is current.
async fn ensure_endpoint(
    conn: &mut PgConnection,
    profile: Uuid,
    ancestor: Uuid,
    relationship: &str,
    src: &str,
    accepted_by: &str,
) -> Result<Uuid> {
    if let (Some(id), _) = endpoint(&mut *conn, profile, ancestor).await? {
        return Ok(id);
    }
    let mut shell = MemberIn::new(profile, relationship);
    shell.deceased = true;
    Ok(super::add_endpoint(
        conn,
        &shell,
        &SrcRef::Id(src.to_string()),
        accepted_by,
        None,
        None,
        Some(ancestor),
        Some("file"),
    )
    .await?
    .id)
}

/// Publish `obs` on its open placement for `ancestor`: endpoint, binding, rank and publication.
/// The caller holds the history head, the document and the ancestor.
#[allow(clippy::too_many_arguments)]
async fn publish(
    conn: &mut PgConnection,
    obs: &Observation,
    profile: Uuid,
    generation: i32,
    ancestor: Uuid,
    src: &str,
    actor: Option<Uuid>,
    review_item: Option<Uuid>,
    accepted_by: &str,
) -> Result<Uuid> {
    let member = ensure_endpoint(&mut *conn, profile, ancestor, &obs.relationship, src, accepted_by).await?;
    bind(&mut *conn, obs.household, profile, &obs.support, Some(ancestor), actor).await?;
    sqlx::query(
        "insert into family_accepted_version (household_id, version_key) values ($1, $2) on conflict do nothing",
    )
    .bind(obs.household)
    .bind(&obs.version_key)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "insert into family_publication
            (household_id, observation_id, document_id, generation, profile_id, ancestor_id, version_key, src_id,
             accepted_by, review_item_id)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
         on conflict (observation_id, generation) do nothing",
    )
    .bind(obs.household)
    .bind(obs.id)
    .bind(obs.document)
    .bind(generation)
    .bind(profile)
    .bind(ancestor)
    .bind(&obs.version_key)
    .bind(src)
    .bind(actor)
    .bind(review_item)
    .execute(&mut *conn)
    .await?;
    Ok(member)
}

/// The shared ancestor that the tag code names in the household: an ancestor id, or the ancestors
/// earlier publications of the same code went to.
async fn tagged_targets(conn: &mut PgConnection, household: Uuid, code: &str) -> Result<Vec<Uuid>> {
    if let Ok(id) = Uuid::parse_str(code) {
        let found: Option<Uuid> =
            sqlx::query_scalar("select id from family_ancestor where id = $1 and household_id = $2")
                .bind(id)
                .bind(household)
                .fetch_optional(&mut *conn)
                .await?;
        if let Some(id) = found {
            return Ok(vec![id]);
        }
    }
    Ok(sqlx::query_scalar(
        "select distinct p.ancestor_id from family_publication p
         join family_source_observation o on o.id = p.observation_id
         where p.household_id = $1 and o.tagged_ancestor = $2 order by 1",
    )
    .bind(household)
    .bind(code)
    .fetch_all(conn)
    .await?)
}

/// A shared ancestor of the household that looks like the same person: deceased, the same
/// relationship on a profile that links it, and the same name when both have one.
async fn adopt_candidate(conn: &mut PgConnection, obs: &Observation, profile: Uuid) -> Result<Option<Uuid>> {
    if !obs.deceased {
        return Ok(None);
    }
    let candidates: Vec<Uuid> = sqlx::query_scalar(
        "select distinct v.ancestor_id from family_link_visible v
         where v.profile_id = $1 and v.relationship = $2 order by 1",
    )
    .bind(profile)
    .bind(&obs.relationship)
    .fetch_all(&mut *conn)
    .await?;
    let name = |f: &Facts| {
        f.get(&Unit::DisplayName)
            .and_then(Value::as_str)
            .map(|s| s.trim().to_lowercase())
    };
    let ours = name(&obs.facts);
    let resolved = shared::current(&mut *conn, &candidates).await?;
    Ok(candidates.into_iter().find(|a| {
        resolved
            .get(a)
            .is_some_and(|(r, _)| ours.is_none() || name(&r.facts).is_none() || name(&r.facts) == ours)
    }))
}

/// The payload of a review item about an observation on a placement.
#[allow(clippy::too_many_arguments)]
fn payload(
    obs: &Observation,
    generation: i32,
    suggested: Option<Uuid>,
    digest: Option<Uuid>,
    candidates: &[Uuid],
    member: &MemberIn,
    src: &SrcIn,
    checks: &[Check],
) -> Result<Value> {
    let mut out = json!({
        "observation_id": obs.id,
        "generation": generation,
        "suggested_ancestor_id": suggested,
        "digest_seen": digest,
        "candidates": candidates,
        "member": serde_json::to_value(member)?,
        // the importer's rules for this relative, which the member's JSON leaves out: keeping it on
        // this profile checks it as the import did ([`held_member`], #328 review round 15)
        FILE_RULES: member.file_rules(),
        "src": serde_json::to_value(src)?,
    });
    // an import check that failed holds the relative, and the item says which (#328 review round 15)
    if checks.iter().any(|c| !c.ok) {
        out["checks"] = serde_json::to_value(checks)?;
    }
    Ok(out)
}

/// The key of a held relative's payload that keeps the importer's rules for it
/// ([`MemberIn::file_rules`]).
pub const FILE_RULES: &str = "file_rules";

/// The relative a shared-relative item holds, with the importer's rules it was read under
/// ([`FILE_RULES`]): the one way an approval reads the held relative back, so keeping it on this
/// profile validates it as the import did, never as a relative a person typed (#328 review round
/// 15). An item written before the rules were kept reads as a relative read from a file.
fn held_member(payload: &Value) -> Result<MemberIn> {
    let member: MemberIn = serde_json::from_value(payload.get("member").cloned().unwrap_or(Value::Null))
        .map_err(|e| Error::Invalid(e.to_string()))?;
    Ok(member.with_file_rules(payload.get(FILE_RULES)))
}

#[allow(clippy::too_many_arguments)]
async fn queue(
    conn: &mut PgConnection,
    kind: &str,
    obs: &Observation,
    profile: Uuid,
    generation: i32,
    suggested: Option<Uuid>,
    candidates: &[Uuid],
    member: &MemberIn,
    src: &SrcIn,
    reason: &str,
    checks: &[Check],
) -> Result<Uuid> {
    let digest = match suggested {
        Some(a) => shared::current(&mut *conn, &[a]).await?.get(&a).map(|(r, _)| r.token()),
        None => None,
    };
    review::create_item(
        conn,
        &ReviewItemIn {
            kind: kind.into(),
            household_id: Some(obs.household),
            profile_id: Some(profile),
            document_id: Some(obs.document),
            reasons: std::iter::once(reason.to_string())
                .chain(crate::acceptance::failed_reasons(checks))
                .collect(),
            payload: payload(obs, generation, suggested, digest, candidates, member, src, checks)?,
            ..ReviewItemIn::default()
        },
    )
    .await
}

/// Route a stored observation of a document on `profile` (section 5.6). `local_previous` is true
/// when the v1.0.4 match already found a local relative of this resource on the profile: a file
/// v1.0.4 imported then keeps importing there, and the person can adopt the relative. `member` and
/// `src` are what the importer mapped, for review items and endpoints.
///
/// `patient_matched` is true when the file's patient is this profile's person: the importer's
/// identity check said "matched", or a person placed the file on the profile. Any other file never
/// feeds a shared ancestor: its relatives take the v1.0.4 local path, where they wait for review
/// (#305 review, finding 2: another person's export uploaded to the wrong profile).
///
/// `checks` are the importer's checks of the relative. A relative with a failed check is never
/// published without a person (#328 review round 15): an item about a shared relative waits with the
/// checks, and a tagged relative nobody has yet takes the local path, where it waits for review
/// with them, as before.
#[allow(clippy::too_many_arguments)]
pub async fn route(
    conn: &mut PgConnection,
    obs: &Observation,
    profile: Uuid,
    member: &MemberIn,
    src: &SrcIn,
    local_previous: bool,
    patient_matched: bool,
    checks: &[Check],
) -> Result<Routed> {
    route_inner(
        conn,
        obs,
        profile,
        member,
        src,
        local_previous,
        patient_matched,
        checks,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn route_inner(
    conn: &mut PgConnection,
    obs: &Observation,
    profile: Uuid,
    member: &MemberIn,
    src: &SrcIn,
    local_previous: bool,
    patient_matched: bool,
    checks: &[Check],
    require_review: bool,
) -> Result<Routed> {
    if !patient_matched {
        return Ok(Routed::Local { adopt: None });
    }
    let binding = open_binding(&mut *conn, profile, &obs.support).await?;
    let tagged = obs.tagged.is_some() && obs.deceased && !local_previous;
    if binding.is_none() && !tagged {
        // a restoration on this profile resumes its prior target (section 5.7)
        if let Some(prior) = prior_target(&mut *conn, obs, profile).await? {
            return to_ancestor(conn, obs, profile, prior, member, src, CHANGE, checks, require_review).await;
        }
        let adopt = adopt_candidate(&mut *conn, obs, profile).await?;
        return Ok(Routed::Local { adopt });
    }
    match binding {
        Some(None) => return Ok(Routed::Local { adopt: None }),
        Some(Some(ancestor)) => {
            return to_ancestor(
                conn,
                obs,
                profile,
                ancestor,
                member,
                src,
                CHANGE,
                checks,
                require_review,
            )
            .await;
        }
        None => {}
    }
    let code = obs.tagged.clone().unwrap_or_default();
    // serialize lookup and creation of one unknown code in the household
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 1305))")
        .bind(format!("{}:{code}", obs.household))
        .execute(&mut *conn)
        .await?;
    let targets = tagged_targets(&mut *conn, obs.household, &code).await?;
    match targets.as_slice() {
        [one] => to_ancestor(conn, obs, profile, *one, member, src, LINK, checks, require_review).await,
        // a new shared relative is made only from a relative every check passed and not pending review
        [] if require_review || checks.iter().any(|c| !c.ok) => Ok(Routed::Local { adopt: None }),
        [] => create(conn, obs, profile, src).await,
        many => {
            let generation = placement(&mut *conn, obs.document, profile, None).await?;
            if decided(&mut *conn, obs.id, generation).await? {
                return Ok(Routed::Replay);
            }
            let item = queue(
                conn,
                LINK,
                obs,
                profile,
                generation,
                None,
                many,
                member,
                src,
                "several shared relatives carry this tag",
                checks,
            )
            .await?;
            Ok(Routed::Queued(item))
        }
    }
}

/// The ancestor a prior publication of this observation on this profile went to, when a stream
/// keeps that binding or the observation is standalone.
async fn prior_target(conn: &mut PgConnection, obs: &Observation, profile: Uuid) -> Result<Option<Uuid>> {
    if matches!(obs.support, Support::Stream { .. }) {
        return Ok(None);
    }
    Ok(sqlx::query_scalar(
        "select ancestor_id from family_publication where observation_id = $1 and profile_id = $2
         order by seq desc limit 1",
    )
    .bind(obs.id)
    .bind(profile)
    .fetch_optional(conn)
    .await?)
}

#[allow(clippy::too_many_arguments)]
async fn to_ancestor(
    conn: &mut PgConnection,
    obs: &Observation,
    profile: Uuid,
    ancestor: Uuid,
    member: &MemberIn,
    src: &SrcIn,
    kind: &str,
    checks: &[Check],
    require_review: bool,
) -> Result<Routed> {
    let generation = placement(&mut *conn, obs.document, profile, None).await?;
    if decided(&mut *conn, obs.id, generation).await? {
        return Ok(Routed::Replay);
    }
    ancestors::lock(&mut *conn, &[ancestor]).await?;
    let (_, unlinked) = endpoint(&mut *conn, profile, ancestor).await?;
    let known: bool = sqlx::query_scalar(
        "select exists (select 1 from family_accepted_version where household_id = $1 and version_key = $2)",
    )
    .bind(obs.household)
    .bind(&obs.version_key)
    .fetch_one(&mut *conn)
    .await?;
    let fits = match kind {
        // a bound stream publishes a version the household accepted before
        CHANGE => known,
        // a tagged relative publishes when its facts are the ancestor's
        _ => shared::current(&mut *conn, &[ancestor])
            .await?
            .get(&ancestor)
            .is_some_and(|(r, _)| agrees(r, obs)),
    };
    let checked = checks.iter().all(|c| c.ok);
    if !require_review && !unlinked && checked && fits && passes(&mut *conn, ancestor, obs, profile).await? {
        let src_id = file_src(&mut *conn, src, profile).await?;
        publish(
            &mut *conn, obs, profile, generation, ancestor, &src_id, None, None, "import",
        )
        .await?;
        // Publishing or making a link visible can expose an existing unresolved conflict on this profile.
        flag_conflicts(&mut *conn, obs.household, &[ancestor]).await?;
        return Ok(Routed::Published {
            ancestor,
            created: false,
        });
    }
    let reason = if unlinked {
        "the profile unlinked this shared relative"
    } else if !checked {
        "an import check failed"
    } else if require_review {
        "the file moved here from another profile"
    } else if kind == CHANGE {
        "a new version of a shared relative"
    } else {
        "the file differs from the shared relative"
    };
    let item = queue(
        conn,
        kind,
        obs,
        profile,
        generation,
        Some(ancestor),
        &[ancestor],
        member,
        src,
        reason,
        checks,
    )
    .await?;
    Ok(Routed::Queued(item))
}

async fn file_src(conn: &mut PgConnection, src: &SrcIn, profile: Uuid) -> Result<String> {
    let src = SrcIn {
        profile_id: Some(profile),
        ..src.clone()
    };
    ensure_src(conn, &SrcRef::New(src), Some(profile)).await
}

/// A tagged relative nobody has: a new ancestor, its endpoint, the publication and the binding.
async fn create(conn: &mut PgConnection, obs: &Observation, profile: Uuid, src: &SrcIn) -> Result<Routed> {
    let generation = placement(&mut *conn, obs.document, profile, None).await?;
    if decided(&mut *conn, obs.id, generation).await? {
        return Ok(Routed::Replay);
    }
    let actor = profile_actor(&mut *conn, profile).await?;
    let ancestor: Uuid =
        sqlx::query_scalar("insert into family_ancestor (household_id, created_by) values ($1, $2) returning id")
            .bind(obs.household)
            .bind(actor)
            .fetch_one(&mut *conn)
            .await?;
    let src_id = file_src(&mut *conn, src, profile).await?;
    publish(
        &mut *conn, obs, profile, generation, ancestor, &src_id, None, None, "import",
    )
    .await?;
    Ok(Routed::Published {
        ancestor,
        created: true,
    })
}

/// Pending shared-relative observations of a document captured before a move dismisses open review
/// items, along with any failed import checks carried on those items.
#[derive(Debug, Default)]
pub struct PendingOnMove {
    checks: BTreeMap<Uuid, Vec<Check>>,
}

/// Capture the open `family_link` and `family_change` observations of `document` (excluding
/// `skip_item`) before a move dismisses them, together with their failed import checks.
pub async fn pending_before_move(
    conn: &mut PgConnection,
    document: Uuid,
    skip_item: Option<Uuid>,
) -> Result<PendingOnMove> {
    let rows: Vec<(Uuid, Option<Value>)> = sqlx::query_as(
        "select (payload->>'observation_id')::uuid, payload->'checks'
         from review_item
         where document_id = $1 and status = 'open'
           and kind in ('family_link', 'family_change')
           and id is distinct from $2
           and payload->>'observation_id' is not null
         order by id",
    )
    .bind(document)
    .bind(skip_item)
    .fetch_all(&mut *conn)
    .await?;
    let mut checks: BTreeMap<Uuid, Vec<Check>> = BTreeMap::new();
    for (obs_id, raw_checks) in rows {
        let entry = checks.entry(obs_id).or_default();
        if let Some(raw) = raw_checks
            && let Ok(parsed) = serde_json::from_value::<Vec<Check>>(raw)
        {
            for check in parsed {
                if !entry.iter().any(|c| c.name == check.name && c.ok == check.ok) {
                    entry.push(check);
                }
            }
        }
    }
    Ok(PendingOnMove { checks })
}

/// Route again the observations of a document that moved to `profile` with no re-import (a
/// SMART Health Card): each one that fed a shared relative before or was pending review follows
/// the new profile's binding or tag, as a new placement (section 5.7, move).
pub async fn reroute_document(conn: &mut PgConnection, document: Uuid, profile: Uuid) -> Result<Vec<Routed>> {
    let pending = pending_before_move(&mut *conn, document, None).await?;
    reroute_document_with(conn, document, profile, &pending).await
}

/// Like [`reroute_document`], using the pending observation IDs and failed import checks captured
/// before the move dismissed open review items.
pub async fn reroute_document_with(
    conn: &mut PgConnection,
    document: Uuid,
    profile: Uuid,
    pending: &PendingOnMove,
) -> Result<Vec<Routed>> {
    let pending_ids: Vec<Uuid> = pending.checks.keys().copied().collect();
    let rows: Vec<ObservationRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {OBSERVATION_COLUMNS} from family_source_observation o
         where o.document_id = $1
           and (exists (select 1 from family_publication p where p.observation_id = o.id)
                or o.id = any($2))
         order by o.entry_locator"
    )))
    .bind(document)
    .bind(&pending_ids)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Vec::new();
    for row in rows {
        let locator: String = sqlx::query_scalar("select entry_locator from family_source_observation where id = $1")
            .bind(row.id)
            .fetch_one(&mut *conn)
            .await?;
        let obs = row.into_observation(true)?;
        let was_pending = pending.checks.contains_key(&obs.id);
        let checks = pending.checks.get(&obs.id).map(Vec::as_slice).unwrap_or(&[]);
        let checked = checks.iter().all(|c| c.ok);
        let member = obs.local_member(profile);
        let src = SrcIn {
            profile_id: Some(profile),
            document_id: Some(document),
            import_ref: Some(locator),
            label: Some("Moved file".into()),
            ..SrcIn::new("fhir_import")
        };
        // a person placed this file on the profile, which stands in for the identity check of the
        // relatives of the Patient the file is about, and of no other Patient's (#328 review round 14)
        let vouched = obs.placement_vouches(true);
        let routed = route_inner(
            &mut *conn,
            &obs,
            profile,
            &member,
            &src,
            false,
            vouched,
            checks,
            was_pending,
        )
        .await?;
        let binding = open_binding(&mut *conn, profile, &obs.support).await?;
        // No job reads the file again: every outcome is settled here (#305 review round 2,
        // finding 7). A stream the new profile keeps local adds the relative there, as a file of
        // that stream would, unless an import check failed or it was pending review on the old profile.
        if matches!(routed, Routed::Local { .. }) && binding == Some(None) && vouched && checked && !was_pending {
            let generation = placement(&mut *conn, obs.document, profile, None).await?;
            if !decided(&mut *conn, obs.id, generation).await? {
                super::add(&mut *conn, &member, &SrcRef::New(src), "import", None, None).await?;
                out.push(Routed::Local { adopt: None });
                continue;
            }
        }
        // A relative the new profile has no binding for would be dropped: it asks where it goes
        // instead, among the relatives it fed or was offered (#305 review, finding 11). So does a
        // relative of another Patient of the file, one with a failed import check, or one that was
        // pending review before the move: a person decides.
        if matches!(routed, Routed::Local { .. }) && (binding.is_none() || !vouched || !checked || was_pending) {
            let before: Vec<Uuid> = sqlx::query_scalar(
                "select distinct t.a from (
                     select p.ancestor_id as a from family_publication p where p.observation_id = $1
                     union all
                     select (r.payload->>'suggested_ancestor_id')::uuid from review_item r
                      where r.kind in ('family_link', 'family_change') and r.payload->>'observation_id' = $1::text
                        and r.payload->>'suggested_ancestor_id' is not null
                     union all
                     select c::uuid from review_item r, jsonb_array_elements_text(r.payload->'candidates') c
                      where r.kind in ('family_link', 'family_change') and r.payload->>'observation_id' = $1::text
                        and jsonb_typeof(r.payload->'candidates') = 'array'
                 ) t join family_ancestor f on f.id = t.a and f.household_id = $2 order by 1",
            )
            .bind(obs.id)
            .bind(obs.household)
            .fetch_all(&mut *conn)
            .await?;
            if !before.is_empty() || !checked || was_pending {
                let generation = placement(&mut *conn, obs.document, profile, None).await?;
                if !decided(&mut *conn, obs.id, generation).await? {
                    let suggested = before.first().copied().filter(|_| before.len() == 1);
                    let reason = if !checked {
                        "an import check failed"
                    } else {
                        "the file moved here from another profile"
                    };
                    let item = queue(
                        &mut *conn, LINK, &obs, profile, generation, suggested, &before, &member, &src, reason, checks,
                    )
                    .await?;
                    out.push(Routed::Queued(item));
                    continue;
                }
            }
        }
        out.push(routed);
    }
    Ok(out)
}

/// Copy the observations of `from` to `to`, a copy of the same file within the household that
/// the caller made (section 5.6): each copy keeps the source entry's standalone id and version key,
/// so a choice of the original follows its copies. The caller checked read access to `from` and
/// write access to `to`. Each copy routes on `to`'s profile as a new placement.
pub async fn copy_document(conn: &mut PgConnection, from: Uuid, to: Uuid) -> Result<Vec<Routed>> {
    let locked = crate::lock_set::lock_document(&mut *conn, to, NO_KEY_UPDATE).await?;
    let target: Option<(Uuid, Option<Uuid>)> = match locked {
        crate::lock_set::RowLock::Taken => {
            sqlx::query_as("select household_id, profile_id from document where id = $1")
                .bind(to)
                .fetch_optional(&mut *conn)
                .await?
        }
        crate::lock_set::RowLock::Gone => None,
    };
    let source: Option<Uuid> = sqlx::query_scalar("select household_id from document where id = $1")
        .bind(from)
        .fetch_optional(&mut *conn)
        .await?;
    let (Some((household, Some(profile))), Some(origin)) = (target, source) else {
        return Err(ancestors::unknown());
    };
    if household != origin {
        return Err(Error::Invalid("a copy stays in its household".into()));
    }
    #[derive(sqlx::FromRow)]
    struct Original {
        entry_locator: String,
        content_sha256: Vec<u8>,
    }
    let rows: Vec<(ObservationRow, Original)> = {
        let observations: Vec<ObservationRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select {OBSERVATION_COLUMNS} from family_source_observation where document_id = $1 order by entry_locator"
        )))
        .bind(from)
        .fetch_all(&mut *conn)
        .await?;
        let mut out = Vec::new();
        for o in observations {
            let original: Original =
                sqlx::query_as("select entry_locator, content_sha256 from family_source_observation where id = $1")
                    .bind(o.id)
                    .fetch_one(&mut *conn)
                    .await?;
            out.push((o, original));
        }
        out
    };
    let mut out = Vec::new();
    for (row, original) in rows {
        // M9: a copy that takes a fresh standalone id loses its lineage
        let standalone = match row.standalone_id {
            Some(_) if resolve::mutant("M9") => Some(Uuid::new_v4()),
            other => other,
        };
        let key = match (standalone, row.standalone_id) {
            (Some(fresh), Some(old)) if fresh != old => {
                let mut content = [0u8; 32];
                content.copy_from_slice(&original.content_sha256);
                version_key(household, &Support::Standalone(fresh), None, &content)
            }
            _ => row.version_key.clone(),
        };
        let copied: Option<ObservationRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "insert into family_source_observation
                (household_id, document_id, entry_locator, ns_kind, ns, patient, resource, source_version, standalone_id,
                 content_sha256, version_key, received, facts, relationship, deceased, tagged_ancestor, file_patient)
             select household_id, $2, entry_locator, ns_kind, ns, patient, resource, source_version, $3,
                    content_sha256, $4, received, facts, relationship, deceased, tagged_ancestor, file_patient
             from family_source_observation where id = $1
             on conflict (document_id, entry_locator) do nothing
             returning {OBSERVATION_COLUMNS}"
        )))
        .bind(row.id)
        .bind(to)
        .bind(standalone)
        .bind(&key)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(copy) = copied else {
            continue;
        };
        let obs = copy.into_observation(false)?;
        let member = obs.local_member(profile);
        let src = SrcIn {
            profile_id: Some(profile),
            document_id: Some(to),
            import_ref: Some(original.entry_locator),
            label: Some("Copied file".into()),
            ..SrcIn::new("fhir_import")
        };
        // a person placed this file on the profile, which stands in for the identity check of the
        // relatives of the Patient the file is about only ([`Observation::placement_vouches`])
        let vouched = obs.placement_vouches(true);
        out.push(route(&mut *conn, &obs, profile, &member, &src, false, vouched, &[]).await?);
    }
    Ok(out)
}

/// An "adopt?" suggestion for a local relative the importer just added.
pub async fn suggest_adopt(
    conn: &mut PgConnection,
    obs: &Observation,
    profile: Uuid,
    local_member: Uuid,
    ancestor: Uuid,
) -> Result<Uuid> {
    let open: Option<Uuid> = sqlx::query_scalar(
        "select id from review_item where kind = 'family_adopt' and status = 'open'
         and payload->>'member_id' = $1::text and payload->>'suggested_ancestor_id' = $2::text",
    )
    .bind(local_member)
    .bind(ancestor)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(id) = open {
        return Ok(id);
    }
    review::create_item(
        conn,
        &ReviewItemIn {
            kind: ADOPT.into(),
            household_id: Some(obs.household),
            profile_id: Some(profile),
            document_id: Some(obs.document),
            reasons: vec!["a shared relative looks like the same person".into()],
            payload: json!({
                "member_id": local_member,
                "observation_id": obs.id,
                "suggested_ancestor_id": ancestor,
            }),
            ..ReviewItemIn::default()
        },
    )
    .await
}

/// Test-only: replace the eligibility view with the mutated join or rank of mutants M1, M4 and M6
/// (section 10.6), so the model and PostgreSQL tests can watch them fail.
#[cfg(feature = "testing")]
pub async fn install_sql_mutants(conn: &mut PgConnection) -> Result<()> {
    let rank = if resolve::mutant("M6") {
        "(select min(q.seq) from family_publication q where q.household_id = p.household_id and q.version_key = p.version_key)"
    } else if resolve::mutant("M4") {
        "(select max(q.seq) from family_publication q where q.household_id = p.household_id and q.version_key = p.version_key)"
    } else {
        "v.version_rank"
    };
    let join = if resolve::mutant("M1") {
        "pl.document_id = p.document_id"
    } else {
        "pl.document_id = p.document_id and pl.generation = p.generation and pl.profile_id = p.profile_id"
    };
    if !["M1", "M4", "M6"].iter().any(|m| resolve::mutant(m)) {
        return Ok(());
    }
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "create or replace view family_eligible_publication as
         select p.id, p.seq, p.household_id, p.ancestor_id, p.profile_id, p.document_id, p.generation,
                p.observation_id, p.src_id, p.accepted_at, p.version_key, {rank}::bigint as version_rank,
                oh_document_is_sensitive(p.document_id) as document_sensitive,
                o.ns_kind, o.ns, o.patient, o.resource, o.standalone_id, o.content_sha256, o.facts
         from family_publication p
         join family_document_placement pl on {join}
         join document d on d.id = p.document_id
         join family_source_observation o on o.id = p.observation_id
         join family_accepted_version v on v.household_id = p.household_id and v.version_key = p.version_key
         where pl.closed_in is null and d.status = 'active' and d.profile_id = p.profile_id"
    )))
    .execute(conn)
    .await?;
    Ok(())
}

// ------------------------------------------------------------------- approval ----

/// What the reviewer decides for one field (section 6, step 6).
#[derive(Debug, Clone, PartialEq)]
pub enum Choice {
    /// Choose the incoming support.
    Take,
    /// Keep the current value (a `set`, or a `clear` when empty).
    Keep,
    /// Type a value (a `set`).
    Value(Value),
}

fn parse_choices(edits: Option<&Value>) -> Result<BTreeMap<Unit, Choice>> {
    let mut out = BTreeMap::new();
    // left out (or null) takes the defaults; any other form is refused, never read as left out
    let map = match edits.and_then(|e| e.get("choices")) {
        None | Some(Value::Null) => return Ok(out),
        Some(Value::Object(map)) => map,
        Some(_) => return Err(Error::Invalid("choices: an object of field to choice".into())),
    };
    for (k, v) in map {
        let unit: Unit = k
            .parse()
            .map_err(|_| Error::Invalid(format!("choices: unknown field {k:?}")))?;
        let choice = match v {
            Value::String(s) if s == "take" => Choice::Take,
            Value::String(s) if s == "keep" => Choice::Keep,
            Value::Object(m) if m.contains_key("value") => Choice::Value(m["value"].clone()),
            _ => {
                return Err(Error::Invalid(format!(
                    "choices: {k} takes \"take\", \"keep\" or {{\"value\": ...}}"
                )));
            }
        };
        out.insert(unit, choice);
    }
    Ok(out)
}

/// The supports that give each unit's value.
fn supports_of(r: &Resolved, inputs: &resolve::Inputs) -> BTreeMap<Unit, BTreeSet<Support>> {
    let by_id: BTreeMap<Uuid, &Support> = inputs.publications.iter().map(|p| (p.id, &p.support)).collect();
    r.provenance
        .iter()
        .map(|(unit, p)| {
            let s = match p {
                Provenance::Sources(ids) => ids
                    .iter()
                    .filter_map(|id| by_id.get(id).map(|s| (*s).clone()))
                    .collect(),
                Provenance::Authored { .. } => BTreeSet::new(),
            };
            (unit.clone(), s)
        })
        .collect()
}

/// The fields whose resolved value or selected support the proposed publication would change, and
/// those the file supplies with a different value (section 6, step 6).
pub fn offered(
    before: &Resolved,
    after: &Resolved,
    inputs_before: &resolve::Inputs,
    inputs_after: &resolve::Inputs,
    obs: &Observation,
) -> BTreeSet<Unit> {
    let mut out = BTreeSet::new();
    for (unit, value) in &obs.facts {
        if *unit != Unit::Sensitivity && before.facts.get(unit) != Some(value) {
            out.insert(unit.clone());
        }
    }
    if resolve::mutant("M10") {
        return out;
    }
    let (sb, sa) = (supports_of(before, inputs_before), supports_of(after, inputs_after));
    let units: BTreeSet<&Unit> = before.facts.keys().chain(after.facts.keys()).collect();
    for unit in units {
        if *unit == Unit::Sensitivity {
            continue;
        }
        if before.facts.get(unit) != after.facts.get(unit) || sb.get(unit) != sa.get(unit) {
            out.insert(unit.clone());
        }
    }
    out
}

/// The diff a reviewer sees for an item: the fields on offer with the current and incoming values,
/// for the suggested target or the candidate `chosen`. A candidate shows only when it shows to the
/// reviewer ([`Viewer::shown`]); a hidden target and a missing one give the same `unavailable`
/// answer, with no id (#305 review, finding 1). `digest` is what an approval of the target sends
/// back, `keep_digest` what keeping the relative on this profile sends back, and `relinks` tells
/// that the approval links a relative the profile unlinked ([`decision_digest`]).
pub async fn preview(conn: &mut PgConnection, item: &ReviewItem, user: Uuid, chosen: Option<Uuid>) -> Result<Value> {
    let ctx = Context::load(&mut *conn, item, user).await?;
    // every target the item offers is resolved once, the same reads whichever the reviewer picked,
    // so a hidden target and one the item does not offer answer alike, in time too (round 2,
    // finding 8)
    let mut shown = BTreeMap::new();
    let mut candidates = Vec::new();
    for a in ctx.suggested.iter().chain(ctx.candidates.iter()).copied() {
        if shown.contains_key(&a) {
            continue;
        }
        if let Some(compared) = ctx.compare(&mut *conn, a).await? {
            candidates.push(json!({"id": a, "display_name": compared.0.facts.get(&Unit::DisplayName)}));
            shown.insert(a, compared);
        }
    }
    let binding = open_binding(&mut *conn, ctx.profile, &ctx.obs.support).await?;
    let keep_digest = decision_digest(item.id, None, binding, (None, false), None, false, false, &[]);
    let edits = chosen.map(|a| json!({"ancestor_id": a}));
    let unavailable = json!({"unavailable": true, "candidates": candidates, "keep_digest": keep_digest});
    let target = match ctx.target(edits.as_ref()) {
        Ok(target) => target,
        // an id the item does not offer answers as a hidden one does
        Err(Error::Invalid(_)) => return Ok(unavailable),
        Err(e) => return Err(e),
    };
    let Some(ancestor) = target else {
        return Ok(json!({"fields": [], "candidates": candidates, "keep_digest": keep_digest}));
    };
    let local_restricted = adopt_restricted(&mut *conn, item).await?;
    let Some((before, mut after, inputs_before, inputs_after)) = shown.remove(&ancestor) else {
        // a relative nobody holds, restored by the same version from this profile: its retained
        // facts stay out of the preview until the restored link shows them (finding 5)
        if let Some((before, mut after)) = restoration(&mut *conn, &ctx, ancestor).await? {
            if local_restricted {
                after.sensitive = true;
            }
            let end = endpoint(&mut *conn, ctx.profile, ancestor).await?;
            let drops = adoption_drops(&mut *conn, item, ctx.profile, end.0).await?;
            let shown = drops_shown(&mut *conn, &ctx.viewer, drops.as_deref()).await?;
            return Ok(with_drops(
                json!({
                    "ancestor_id": ancestor,
                    "digest": decision_digest(item.id, Some(ancestor), binding, end, Some(before.token()), after.sensitive, true, &drop_ids(drops.as_deref())),
                    "restricts_access": after.sensitive && !before.sensitive,
                    "keep_digest": keep_digest,
                    "relinks": end.1,
                    "restores": true,
                    "fields": [],
                    "candidates": candidates,
                }),
                shown,
            ));
        }
        return Ok(unavailable);
    };
    if local_restricted {
        after.sensitive = true;
    }
    let end = endpoint(&mut *conn, ctx.profile, ancestor).await?;
    let drops = adoption_drops(&mut *conn, item, ctx.profile, end.0).await?;
    let shown = drops_shown(&mut *conn, &ctx.viewer, drops.as_deref()).await?;
    let fields: Vec<Value> = offered(&before, &after, &inputs_before, &inputs_after, &ctx.obs)
        .into_iter()
        .map(|unit| {
            json!({
                "field": unit.to_string(),
                "current": before.facts.get(&unit),
                "incoming": ctx.obs.facts.get(&unit),
                "after": after.facts.get(&unit),
            })
        })
        .collect();
    Ok(with_drops(
        json!({
            "ancestor_id": ancestor,
            "digest": decision_digest(item.id, Some(ancestor), binding, end, Some(before.token()), after.sensitive, false, &drop_ids(drops.as_deref())),
            "keep_digest": keep_digest,
            "relinks": end.1,
            // approving makes the relative sensitive: readers without sensitive access lose it, even
            // when no field changes (#305 review round 4)
            "restricts_access": after.sensitive && !before.sensitive,
            "fields": fields,
            "candidates": candidates,
        }),
        shown,
    ))
}

/// An adoption's preview with the parent links its approval would drop that the reviewer sees
/// ([`drops_shown`]); any other item's as it is.
fn with_drops(mut preview: Value, drops: Option<Vec<Value>>) -> Value {
    if let Some(drops) = drops {
        preview[DROPPED_EDGES] = Value::Array(drops);
    }
    preview
}

/// The values a `family_conflict` item asks the reviewer to choose between, when the shared relative
/// shows to the reviewer ([`Viewer::shown`]); otherwise `unavailable`. `digest` is what an approval
/// sends back.
pub async fn preview_conflict(conn: &mut PgConnection, item: &ReviewItem, user: Uuid) -> Result<Value> {
    let (ancestor, household) = conflict_target(item)?;
    let viewer = Viewer::load(&mut *conn, user, household, item.profile_id).await?;
    let Some((now, loaded)) = conflict_shown(&mut *conn, &viewer, item, ancestor).await? else {
        return Ok(json!({"unavailable": true}));
    };
    let doc_ids: Vec<Uuid> = loaded
        .cited
        .values()
        .filter(|c| viewer.opens.contains(&c.document_id))
        .map(|c| c.document_id)
        .collect();
    let filenames: BTreeMap<Uuid, String> = if doc_ids.is_empty() {
        BTreeMap::new()
    } else {
        sqlx::query_as::<_, (Uuid, Option<String>)>("select id, filename from document where id = any($1)")
            .bind(&doc_ids)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .filter_map(|(id, name)| Some((id, name?)))
            .collect()
    };
    let sources_of = |pubs: &[Uuid]| -> Vec<Value> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for pub_id in pubs {
            let Some(c) = loaded.cited.get(pub_id) else {
                continue;
            };
            if !viewer.opens.contains(&c.document_id) || !seen.insert(c.src_id.clone()) {
                continue;
            }
            let filename = filenames
                .get(&c.document_id)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            out.push(json!({
                "src_id": c.src_id,
                "document_id": c.document_id,
                "filename": filename,
            }));
        }
        out
    };
    let conflicts: Vec<Value> = now
        .conflicts
        .iter()
        .map(|c| {
            json!({
                "field": c.unit.to_string(),
                "current": now.facts.get(&c.unit),
                "values": c.values.iter().map(|v| v.value.clone()).collect::<Vec<_>>(),
                "sources": c.values.iter().map(|v| sources_of(&v.publications)).collect::<Vec<_>>(),
                // the other field's value that withholds this one: a reason, not a choice
                "withheld_by": c.withheld_by.as_ref().map(|(u, v)| json!({"field": u.to_string(), "value": v})),
            })
        })
        .collect();
    Ok(json!({
        "ancestor_id": ancestor,
        "display_name": now.facts.get(&Unit::DisplayName),
        "digest": decision_digest(item.id, Some(ancestor), None, (None, false), Some(now.token()), false, false, &[]),
        "conflicts": conflicts,
    }))
}

fn conflict_target(item: &ReviewItem) -> Result<(Uuid, Uuid)> {
    let ancestor = item
        .payload
        .get("ancestor_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| Error::Review("the item names no shared relative".into()))?;
    let household = item
        .household_id
        .ok_or_else(|| Error::Review("the item names no household".into()))?;
    Ok((ancestor, household))
}

/// The state a reviewer decided on, as one value: the item, the target, the stream's binding, the
/// profile's endpoint for the target and whether the profile unlinked it, the target's facts,
/// whether the relative is sensitive once the approval publishes, and the parent links an adoption
/// drops ([`adoption_drops`]; empty for any other item). The preview returns it and the
/// approval recomputes it under the write locks, so a change to any of these after the preview
/// sends the item back (#305 review, findings 6, 7, 8; round 4: a file that turned sensitive after
/// the preview).
#[allow(clippy::too_many_arguments)]
fn decision_digest(
    item: Uuid,
    target: Option<Uuid>,
    binding: Option<Option<Uuid>>,
    endpoint: (Option<Uuid>, bool),
    facts: Option<Uuid>,
    sensitive_after: bool,
    blind_restore: bool,
    drops: &[Uuid],
) -> Uuid {
    let mut h = Sha256::new();
    h.update(b"ownhealth family decision v2");
    h.update(item.as_bytes());
    let mut part = |tag: u8, id: Option<Uuid>| {
        h.update([tag, u8::from(id.is_some())]);
        h.update(id.unwrap_or_default().as_bytes());
    };
    part(1, target);
    part(2, binding.flatten());
    part(3, endpoint.0);
    part(4, facts);
    h.update([
        u8::from(binding.is_some()),
        u8::from(endpoint.1),
        u8::from(sensitive_after),
        u8::from(blind_restore),
    ]);
    // the parent links an adoption drops, in the order it plans them (#328 review round 14)
    h.update((drops.len() as u64).to_be_bytes());
    for id in drops {
        h.update(id.as_bytes());
    }
    let mut b = [0u8; 16];
    b.copy_from_slice(&h.finalize()[..16]);
    Uuid::from_bytes(b)
}

/// The digest an approval sends back: required, never the one the item was queued with.
fn digest_sent(edits: Option<&Value>) -> Result<Uuid> {
    edits
        .and_then(|e| e.get("digest_seen"))
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| Error::Lifecycle(ancestors::SHARED_RELATIVE_CHANGED.into()))
}

/// Who reviews an item, and what of the household they may read: the documents they can open and
/// their own grant on the item's profile.
struct Viewer {
    user: Uuid,
    household: Uuid,
    own: Option<crate::access::Permission>,
    opens: BTreeSet<Uuid>,
}

impl Viewer {
    /// The viewer behind `own`, a reader's own grant on a profile of the household.
    async fn of(conn: &mut PgConnection, own: &crate::access::Permission) -> Result<Viewer> {
        let (user, household) = (own.user_id(), own.profile.household_id);
        let opens = approver_opens(&mut *conn, user, household).await?;
        Ok(Viewer {
            user,
            household,
            own: Some(own.own_only()),
            opens,
        })
    }

    async fn load(conn: &mut PgConnection, user: Uuid, household: Uuid, profile: Option<Uuid>) -> Result<Viewer> {
        let own = match profile {
            Some(p) => {
                let principal = crate::access::Principal::session(user, household);
                match crate::access::effective_permission(&mut *conn, &principal, p).await {
                    Ok(perm) => Some(perm.own_only()),
                    Err(Error::AccessDenied { .. }) => None,
                    Err(e) => return Err(e),
                }
            }
            None => None,
        };
        let opens = approver_opens(&mut *conn, user, household).await?;
        Ok(Viewer {
            user,
            household,
            own,
            opens,
        })
    }

    /// `ancestor`'s current inputs, resolved, when the shared relative shows to the reviewer: every
    /// file behind it opens to them (or carries the version `keys` being published), its
    /// sensitivity is within their own grant, and when a person wrote any of it, they see it through
    /// a visible link (#305 review, finding 1). None for a hidden and a missing ancestor alike.
    async fn shown(
        &self,
        conn: &mut PgConnection,
        ancestor: Uuid,
        keys: &[Vec<u8>],
        profile: Uuid,
    ) -> Result<Option<(Resolved, shared::Loaded)>> {
        let Some(own) = &self.own else {
            return Ok(None);
        };
        let access = Access {
            profile,
            keys,
            opens: Some(&self.opens),
        };
        let Some((resolved, loaded)) = readable_inputs(&mut *conn, ancestor, &access).await? else {
            return Ok(None);
        };
        if !super::gate::visible(own, true, resolved.sensitive) {
            return Ok(None);
        }
        if !loaded.attribution.is_empty()
            && !super::gate::ancestor_seen(&mut *conn, self.user, self.household, ancestor, resolved.sensitive).await?
        {
            return Ok(None);
        }
        Ok(Some((resolved, loaded)))
    }
}

struct Context {
    obs: Observation,
    profile: Uuid,
    generation: i32,
    suggested: Option<Uuid>,
    candidates: Vec<Uuid>,
    viewer: Viewer,
}

impl Context {
    async fn load(conn: &mut PgConnection, item: &ReviewItem, user: Uuid) -> Result<Context> {
        let p = &item.payload;
        let uuid = |k: &str| p.get(k).and_then(Value::as_str).and_then(|s| Uuid::parse_str(s).ok());
        let obs_id = uuid("observation_id").ok_or_else(|| Error::Review("the item names no observation".into()))?;
        let obs = observation(&mut *conn, obs_id)
            .await?
            .ok_or_else(|| Error::Review("the observation is gone".into()))?;
        let profile = item
            .profile_id
            .ok_or_else(|| Error::Review("the item names no profile".into()))?;
        let generation = p
            .get("generation")
            .and_then(Value::as_i64)
            .and_then(|g| i32::try_from(g).ok())
            .unwrap_or(0);
        let candidates = p
            .get("candidates")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().and_then(|s| Uuid::parse_str(s).ok()))
                    .collect()
            })
            .unwrap_or_default();
        let viewer = Viewer::load(&mut *conn, user, obs.household, Some(profile)).await?;
        Ok(Context {
            obs,
            profile,
            generation,
            suggested: uuid("suggested_ancestor_id"),
            candidates,
            viewer,
        })
    }

    /// The target: the suggestion, or the reviewer's choice among the candidates.
    fn target(&self, edits: Option<&Value>) -> Result<Option<Uuid>> {
        let chosen = edits
            .and_then(|e| e.get("ancestor_id"))
            .and_then(Value::as_str)
            .and_then(|s| Uuid::parse_str(s).ok());
        match chosen {
            Some(a) if self.candidates.contains(&a) || Some(a) == self.suggested => Ok(Some(a)),
            Some(_) => Err(Error::Invalid("ancestor_id: not a target this item offers".into())),
            None => Ok(self.suggested),
        }
    }

    /// The current and proposed resolutions, when the target shows to the reviewer.
    async fn compare(
        &self,
        conn: &mut PgConnection,
        ancestor: Uuid,
    ) -> Result<Option<(Resolved, Resolved, resolve::Inputs, resolve::Inputs)>> {
        let keys = [self.obs.version_key.clone()];
        let Some((before, loaded)) = self.viewer.shown(&mut *conn, ancestor, &keys, self.profile).await? else {
            return Ok(None);
        };
        let mut inputs = loaded.inputs.clone();
        inputs.publications.push(proposed(&mut *conn, &self.obs).await?);
        let after = resolve::resolve(&inputs);
        Ok(Some((before, after, loaded.inputs, inputs)))
    }
}

/// The documents of the household the approver can open under the file route's rule.
async fn approver_opens(conn: &mut PgConnection, user: Uuid, household: Uuid) -> Result<BTreeSet<Uuid>> {
    let principal = crate::access::Principal::session(user, household);
    let docs: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "select d.id, d.profile_id from document d
         where d.household_id = $1 and d.profile_id is not null and d.status = 'active'
           and exists (select 1 from family_publication p where p.document_id = d.id
                       union all select 1 from family_source_observation o where o.document_id = d.id)",
    )
    .bind(household)
    .fetch_all(&mut *conn)
    .await?;
    let mut by_profile: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
    for (doc, profile) in docs {
        by_profile.entry(profile).or_default().push(doc);
    }
    let mut out = BTreeSet::new();
    for (profile, docs) in by_profile {
        let perm = match crate::access::effective_permission(&mut *conn, &principal, profile).await {
            Ok(p) => p.own_only(),
            Err(Error::AccessDenied { .. }) => continue,
            Err(e) => return Err(e),
        };
        let open = crate::documents::files_open(&mut *conn, &perm, &docs).await?;
        for doc in open {
            let sensitive = crate::documents::document_is_sensitive(&mut *conn, doc).await?;
            if !sensitive || perm.may_read_sensitive("read:records") {
                out.insert(doc);
            }
        }
    }
    Ok(out)
}

/// Whether `profile` shows shared relative `ancestor` now: a visible link of the profile to it.
async fn profile_shows(conn: &mut PgConnection, profile: Uuid, ancestor: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select exists (select 1 from family_link_visible where profile_id = $1 and ancestor_id = $2)",
    )
    .bind(profile)
    .bind(ancestor)
    .fetch_one(conn)
    .await?)
}

/// The one rule for a `family_conflict` item, which [`item_opens`], [`preview_conflict`] and
/// [`accept_conflict`] all call: the item opens only while its own profile shows the relative now
/// (an unlink or a link that went dormant hides it, whatever other profile the reader sees the
/// relative through), and the relative shows to the reader ([`Viewer::shown`]). Its current inputs,
/// resolved, when it opens (#305 review round 5, finding 1).
async fn conflict_shown(
    conn: &mut PgConnection,
    viewer: &Viewer,
    item: &ReviewItem,
    ancestor: Uuid,
) -> Result<Option<(Resolved, shared::Loaded)>> {
    let Some(profile) = item.profile_id else {
        return Ok(None);
    };
    if !profile_shows(&mut *conn, profile, ancestor).await? {
        return Ok(None);
    }
    viewer.shown(&mut *conn, ancestor, &[], Uuid::nil()).await
}

/// The reason a conflict item closes when its profile stops showing the relative.
pub const NO_LONGER_SHOWN: &str = "the relative no longer shows on this profile";

/// Close every open `family_conflict` item about `ancestor` whose profile no longer shows it (an
/// unlink, or a link whose last file left): it could no longer open ([`conflict_shown`]), and an open
/// item would keep [`flag_conflicts`] from asking that profile again once it shows the relative.
pub async fn close_unshown_conflicts(conn: &mut PgConnection, ancestor: Uuid) -> Result<u64> {
    Ok(sqlx::query(
        "update review_item i set status = 'rejected', decided_at = now(), decision_reason = $2
          where i.kind = 'family_conflict' and i.status = 'open' and i.payload->>'ancestor_id' = $1::text
            and not exists (select 1 from family_link_visible v
                             where v.profile_id = i.profile_id and v.ancestor_id = $1)",
    )
    .bind(ancestor)
    .bind(NO_LONGER_SHOWN)
    .execute(conn)
    .await?
    .rows_affected())
}

/// Whether a family review item may show to `perm`, the one check every read, count, preview and
/// change of a family item goes through (#305 review rounds 1 and 2, findings 1, 2 and 8). The item
/// must name the reader's profile. A file-backed item shows only while its file shows to the
/// reader's own grant there ([`file_shows`], sensitivity included) on the placement it was made for:
/// a file that moved, left or became sensitive hides the relative it carries. A conflict shows only
/// while its own profile shows the relative and the relative shows to the reader ([`conflict_shown`],
/// which the preview and the approval call too): a hidden and a missing relative hide the item
/// alike, and neither its fields nor its count reach the reader.
pub async fn item_opens(conn: &mut PgConnection, item: &ReviewItem, perm: &crate::access::Permission) -> Result<bool> {
    let own = perm.own_only();
    let Some(profile) = item.profile_id.filter(|p| *p == own.profile.id) else {
        return Ok(false);
    };
    if item.kind == CONFLICT {
        let Ok((ancestor, household)) = conflict_target(item) else {
            return Ok(false);
        };
        if household != own.profile.household_id {
            return Ok(false);
        }
        let viewer = Viewer::of(&mut *conn, &own).await?;
        return Ok(conflict_shown(&mut *conn, &viewer, item, ancestor).await?.is_some());
    }
    let Some(doc) = item.document_id else {
        return Ok(false);
    };
    if !file_shows(&mut *conn, &own, doc).await? {
        return Ok(false);
    }
    // an i32, as everywhere else: one statement bound with two integer widths on one connection
    // reuses the first width's prepared statement and fails
    let Some(generation) = item
        .payload
        .get("generation")
        .and_then(Value::as_i64)
        .and_then(|g| i32::try_from(g).ok())
    else {
        return Ok(true);
    };
    Ok(sqlx::query_scalar(
        "select exists (select 1 from family_document_placement
                        where document_id = $1 and generation = $2 and profile_id = $3 and closed_in is null)",
    )
    .bind(doc)
    .bind(generation)
    .bind(profile)
    .fetch_one(conn)
    .await?)
}

/// Whether file `doc` shows to `own`, a reader's own grant: it opens on that grant's profile, and a
/// file another entry made sensitive needs read:sensitive too.
async fn file_shows(conn: &mut PgConnection, own: &crate::access::Permission, doc: Uuid) -> Result<bool> {
    if !crate::documents::file_opens(&mut *conn, own, doc).await? {
        return Ok(false);
    }
    Ok(!crate::documents::document_is_sensitive(&mut *conn, doc).await? || own.may_read_sensitive("read:records"))
}

/// Whether a relative a file import held on the local path (`fhir_unmapped` with a `family_member`
/// projection) shows to `perm`: the same live file check as a shared-relative item, so a file made
/// sensitive by another of its entries hides the relative it holds (#305 review round 2, finding 2).
/// Any other item passes.
pub async fn held_relative_opens(
    conn: &mut PgConnection,
    item: &ReviewItem,
    perm: &crate::access::Permission,
) -> Result<bool> {
    if item.kind != "fhir_unmapped" || item.payload.get("projection").and_then(Value::as_str) != Some("family_member") {
        return Ok(true);
    }
    let own = perm.own_only();
    if item.profile_id.is_some_and(|p| p != own.profile.id) {
        return Ok(false);
    }
    // an item that lost its file (moved, then deleted with the other profile) still names the relative
    if let Some(doc) = item.document_id
        && !file_shows(&mut *conn, &own, doc).await?
    {
        return Ok(false);
    }
    replaced_relative_shows(conn, &own, item).await
}

/// Whether the relative a held one would replace shows to `own`, in its later versions too (issue 551): the
/// update may carry no label when the stored relative does.
async fn replaced_relative_shows(
    conn: &mut PgConnection,
    own: &crate::access::Permission,
    item: &ReviewItem,
) -> Result<bool> {
    let Some(old) = item.payload.get("supersedes").and_then(Value::as_str) else {
        return Ok(true);
    };
    if own.may_read_sensitive("read:records") {
        return Ok(true);
    }
    let Ok(old) = Uuid::parse_str(old) else {
        return Ok(false);
    };
    let versions: Vec<Uuid> = sqlx::query_scalar(
        "with recursive version as ( \
           select id from family_member where id = $1 \
           union select m.id from family_member m join version v on m.supersedes = v.id) \
         select id from version",
    )
    .bind(old)
    .fetch_all(&mut *conn)
    .await?;
    for id in &versions {
        let shows = super::get(&mut *conn, *id)
            .await?
            .is_some_and(|m| m.profile_id == own.profile.id && super::gate::sees(own, &m));
        if !shows {
            return Ok(false);
        }
    }
    Ok(!versions.is_empty())
}

/// Whether `kind` is one of the shared-relative review kinds.
pub fn is_family_kind(kind: &str) -> bool {
    matches!(kind, LINK | CHANGE | CONFLICT | ADOPT)
}

/// The payload a family review item shows: never a target, a candidate, a digest or a conflict's
/// fields. Those name shared relatives, or carry a condition's text, the reader may not see; the
/// preview lists what they may (#305 review, finding 1; round 2, finding 2).
pub fn public_payload(kind: &str, payload: &mut Value) {
    if !is_family_kind(kind) {
        return;
    }
    if let Some(p) = payload.as_object_mut() {
        for key in [
            "suggested_ancestor_id",
            "candidates",
            "digest_seen",
            "ancestor_id",
            "fields",
            // the approval's own answer lists the drops its approver sees ([`dropped_shown`])
            DROPPED_EDGES,
        ] {
            p.shift_remove(key);
        }
    }
}

/// Close an item without publishing (section 6, step 2).
async fn close_item(conn: &mut PgConnection, item: Uuid, user: Uuid, reason: &str) -> Result<()> {
    sqlx::query(
        "update review_item set status = 'rejected', decided_by = $1, decided_at = now(), decision_reason = $2
         where id = $3 and status = 'open'",
    )
    .bind(user)
    .bind(reason)
    .bind(item)
    .execute(conn)
    .await?;
    Ok(())
}

/// The answer to an approval whose target does not show to the reviewer, or that the item does
/// not offer: the same for both, so it tells nothing about a relative the reviewer may not see.
const CLOSED: &str = "the relative's other files are closed to you; leave this for someone who can open them";

/// The reason an item closes when its file moved or left (section 6, step 2).
pub const FILE_MOVED: &str = "file moved or retracted";

/// The authored result must hold up as a person's correction of the shared relative would: a typed
/// birth after an authored death is refused, as the family editor refuses it (#305 review,
/// finding 16). Values the current facts already hold keep the checks they were stored with.
fn valid_member(profile: Uuid, relationship: &str, before: &Resolved, after: &Resolved) -> Result<MemberIn> {
    let mut old = super::Member::shell(profile, relationship);
    resolve::apply_facts(&mut old, &before.facts, &before.condition_order);
    resolve::member_in_of(profile, relationship, &after.facts, &after.condition_order)
        .normalized_correction(Some(&old), None)
}

/// A born value as a person types it: the keys [`resolve::units_of`] writes, of their own types.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BornValue {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    precision: Option<super::DatePrecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    year: Option<i32>,
}

/// A death value as a person types it.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DeathValue {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    precision: Option<super::DatePrecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    age: Option<i32>,
}

/// A value a reviewer typed for `unit`, decoded strictly into the unit's own form: a condition with
/// only a condition's fields, a date with a string date and integer year or age, text as text. A
/// value of any other shape is refused, never read in part (#305 review round 2, finding 11).
fn typed_value(unit: &Unit, v: &Value) -> Result<Value> {
    fn strict<T: serde::de::DeserializeOwned + serde::Serialize>(unit: &Unit, v: &Value) -> Result<Value> {
        let decoded: T = serde_json::from_value(v.clone())
            .map_err(|e| Error::Invalid(format!("choices: {unit} takes a value of its own form: {e}")))?;
        serde_json::to_value(decoded).map_err(|e| Error::Invalid(format!("choices: {unit}: {e}")))
    }
    let value = match unit {
        Unit::Condition(_) => strict::<super::FamilyCondition>(unit, v)?,
        Unit::Born => strict::<BornValue>(unit, v)?,
        Unit::Death => strict::<DeathValue>(unit, v)?,
        Unit::Sensitivity => strict::<Vec<String>>(unit, v)?,
        Unit::Restricted => {
            return Err(Error::Invalid("choices: restricted cannot be typed".into()));
        }
        _ => strict::<String>(unit, v)?,
    };
    Ok(shared::normalized_value(unit, value))
}

/// `ops` as authored changes after the last of `inputs`, each marked as [`shared::author`] will
/// mark it ([`resolve::authored_sensitive`]).
fn with_authored(inputs: &resolve::Inputs, ops: &[(Unit, Op)]) -> resolve::Inputs {
    let mut out = inputs.clone();
    let next_seq = inputs.authored.iter().map(|a| a.seq).max().unwrap_or(0) + 1;
    for (i, (unit, op)) in ops.iter().enumerate() {
        out.authored.push(resolve::AuthoredChange {
            seq: next_seq + i as i64,
            unit: unit.clone(),
            op: op.clone(),
            sensitive: resolve::authored_sensitive(inputs, unit, op),
        });
    }
    out
}

/// The one path from a reviewer's choices to the operations an approval stores (#305 review round
/// 2, finding 11): when any value was typed (`typed`), the result of `ops` over `inputs` is
/// validated as the whole relative the family editor would save, every condition included, and each
/// typed value is stored as that validation wrote it. Returns the operations to store and their
/// result. A typed value validation cannot hold is refused.
fn validated_ops(
    profile: Uuid,
    relationship: &str,
    before: &Resolved,
    inputs: &resolve::Inputs,
    ops: Vec<(Unit, Op)>,
    typed: &BTreeSet<Unit>,
) -> Result<(Vec<(Unit, Op)>, Resolved)> {
    let first = resolve::resolve(&with_authored(inputs, &ops));
    if typed.is_empty() {
        return Ok((ops, first));
    }
    let member = valid_member(profile, relationship, before, &first)?;
    let mut canonical: BTreeMap<Unit, Value> = resolve::units_of(&member)
        .into_iter()
        .filter(|(u, _)| !matches!(u, Unit::Condition(_)))
        .collect();
    // the member's conditions, in the order they were read from the result (resolve::apply_facts)
    let shown = first.condition_order.iter().filter(|u| {
        first
            .facts
            .get(*u)
            .is_some_and(|v| serde_json::from_value::<super::FamilyCondition>(v.clone()).is_ok())
    });
    for (unit, c) in shown.zip(member.conditions.iter()) {
        let v = serde_json::to_value(c).map_err(|e| Error::Invalid(format!("conditions: {e}")))?;
        canonical.insert(unit.clone(), v);
    }
    let ops = ops
        .into_iter()
        .map(|(unit, op)| match op {
            Op::Set(_) if typed.contains(&unit) => match canonical.get(&unit) {
                Some(v) => {
                    let v = shared::normalized_value(&unit, v.clone());
                    Ok((unit, Op::Set(v)))
                }
                None => Err(Error::Invalid(format!("choices: {unit} cannot hold that value"))),
            },
            other => Ok((unit, other)),
        })
        .collect::<Result<Vec<_>>>()?;
    let result = resolve::resolve(&with_authored(inputs, &ops));
    Ok((ops, result))
}

const EDITOR_ONLY: &str = "Only an editor of this shared relative can change it.";
const CANNOT_OPEN_FILE: &str = "You cannot open the file this relative comes from.";
const CONFLICT_CLOSED: &str = "the relative's files are closed to you; leave this for someone who can open them";
const ONLY_CURRENT_LOCAL: &str = "only a current local relative can be shared";
const ONLY_DECEASED: &str = "only a deceased relative can be shared";
const KEEPS_LOCAL: &str = "the profile now keeps this relative local";
const OTHER_SHARED: &str = "the file's stream now points to another shared relative";

fn editor_only() -> Error {
    Error::AccessDenied {
        code: "forbidden".into(),
        message: EDITOR_ONLY.into(),
        allowed: Vec::new(),
    }
}

/// User-facing refusal strings emitted by shared-family review, for the wording lint
/// (`server/crates/ownhealth/tests/wording_all.rs`).
pub fn phrases() -> Value {
    json!({
        "editor_only": EDITOR_ONLY,
        "cannot_open_file": CANNOT_OPEN_FILE,
        "closed": CLOSED,
        "conflict_closed": CONFLICT_CLOSED,
        "file_moved": FILE_MOVED,
        "no_longer_shown": NO_LONGER_SHOWN,
        "settled": SETTLED,
        "decided_elsewhere": DECIDED_ELSEWHERE,
        "shared_relative_changed": ancestors::SHARED_RELATIVE_CHANGED,
        "promotion_imported": ancestors::PROMOTION_IMPORTED_MESSAGE,
        "only_current_local": ONLY_CURRENT_LOCAL,
        "only_deceased": ONLY_DECEASED,
        "keeps_local": KEEPS_LOCAL,
        "other_shared": OTHER_SHARED,
    })
}

/// Whether the approval restores what nobody holds any more: no profile sees `ancestor`, and this
/// same version was published to it from this profile before. A restoration writes no authored
/// change, so every retained authored choice stays (#305 review, finding 5).
async fn restores(conn: &mut PgConnection, ancestor: Uuid, obs: &Observation, profile: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select not exists (select 1 from family_link_visible where ancestor_id = $1)
            and exists (select 1 from family_publication
                        where ancestor_id = $1 and profile_id = $2 and version_key = $3)",
    )
    .bind(ancestor)
    .bind(profile)
    .bind(&obs.version_key)
    .fetch_one(conn)
    .await?)
}

/// A restoration the reviewer may approve without seeing the relative (#305 review round 2,
/// finding 5): nobody holds `ancestor` any more, this same version was published to it from this
/// profile before ([`restores`]), and the reviewer opens the file that brings it back. Its
/// authored history, which hides it from a reviewer with no visible link ([`Viewer::shown`]),
/// stays whole: the approval writes no authored change, and the preview shows no retained fact,
/// which the restored link then shows to whoever it authorizes. Returns the relative now and with
/// the file restored.
async fn restoration(conn: &mut PgConnection, ctx: &Context, ancestor: Uuid) -> Result<Option<(Resolved, Resolved)>> {
    if !ctx.viewer.opens.contains(&ctx.obs.document) || !restores(&mut *conn, ancestor, &ctx.obs, ctx.profile).await? {
        return Ok(None);
    }
    let mut now = shared::current(&mut *conn, &[ancestor]).await?;
    let Some((before, loaded)) = now.remove(&ancestor) else {
        return Ok(None);
    };
    let mut inputs = loaded.inputs;
    inputs.publications.push(proposed(&mut *conn, &ctx.obs).await?);
    Ok(Some((before, resolve::resolve(&inputs))))
}

/// The state the reviewer decided on (`seen`) is the state now: otherwise the item goes back with
/// a 409 and the client previews again.
fn unchanged(seen: Uuid, now: Uuid) -> Result<()> {
    if seen != now {
        return Err(Error::Lifecycle(ancestors::SHARED_RELATIVE_CHANGED.into()));
    }
    Ok(())
}

/// The one check every approval of a shared relative passes, in the write transaction after the
/// history head and the ancestor are locked (section 6, steps 5 and 7): the state the reviewer
/// decided on is still the state now (`seen` against [`decision_digest`]), the reviewer still sees
/// the relative, the result passes the editor's date rules, and a change to the relative comes from
/// one of its editors. `restoring` is true when the approval restores the relative to a profile
/// with no new authored change ([`restores`]).
#[allow(clippy::too_many_arguments)]
fn precondition(
    seen: Uuid,
    now: Uuid,
    profile: Uuid,
    relationship: &str,
    before: &Resolved,
    result: &Resolved,
    authored: bool,
    may_edit: bool,
    restoring: bool,
) -> Result<()> {
    unchanged(seen, now)?;
    if authored {
        valid_member(profile, relationship, before, result)?;
    }
    // who may read the relative is part of what changes: a file that makes it sensitive hides it
    // from ordinary readers on every profile that links it (finding 12)
    let changes = authored || result.facts != before.facts || result.sensitive != before.sensitive;
    if changes && !may_edit && !(restoring && !authored) {
        return Err(editor_only());
    }
    Ok(())
}

/// Approve a `family_link` or `family_change` item (section 6). `edits` carries `digest_seen` (the
/// preview's `digest`, or its `keep_digest` with `keep_local: true`), and may carry `ancestor_id`
/// (a target among the candidates) and `choices` ({field: "take" | "keep" | {"value": v}}, "take"
/// by default).
pub async fn accept(
    conn: &mut PgConnection,
    item: &ReviewItem,
    user: Uuid,
    edits: Option<&Value>,
) -> Result<Vec<Uuid>> {
    let ctx = Context::load(&mut *conn, item, user).await?;
    // 1. the history head is held (review::accept_in); then the document, then the ancestor
    let doc = locked_document(&mut *conn, ctx.obs.document).await?;
    // 2. the placement, the document and the observation still line up
    let open: bool = sqlx::query_scalar(
        "select exists (select 1 from family_document_placement
                        where document_id = $1 and generation = $2 and profile_id = $3 and closed_in is null)",
    )
    .bind(ctx.obs.document)
    .bind(ctx.generation)
    .bind(ctx.profile)
    .fetch_one(&mut *conn)
    .await?;
    if !open || doc != Some(("active".into(), Some(ctx.profile))) {
        close_item(&mut *conn, item.id, user, FILE_MOVED).await?;
        return Ok(Vec::new());
    }
    // 3. the approver can open the document
    if !ctx.viewer.opens.contains(&ctx.obs.document) {
        return Err(Error::AccessDenied {
            code: "forbidden".into(),
            message: CANNOT_OPEN_FILE.into(),
            allowed: Vec::new(),
        });
    }
    let member_in = held_member(&item.payload)?;
    let src_in: SrcIn = serde_json::from_value(item.payload.get("src").cloned().unwrap_or(Value::Null))
        .map_err(|e| Error::Invalid(e.to_string()))?;
    let seen = digest_sent(edits);
    // 4. the binding still means the suggested ancestor, which still exists
    let binding = open_binding(&mut *conn, ctx.profile, &ctx.obs.support).await?;
    if edits.and_then(|e| e.get("keep_local")) == Some(&Value::Bool(true)) {
        if seen? != decision_digest(item.id, None, binding, (None, false), None, false, false, &[]) {
            return Err(Error::Lifecycle(ancestors::SHARED_RELATIVE_CHANGED.into()));
        }
        return keep_local(conn, &ctx, binding, &member_in, &src_in, user).await;
    }
    let target = match ctx.target(edits) {
        Ok(target) => target,
        // an id the item does not offer answers as a hidden one does
        Err(Error::Invalid(_)) => return Err(Error::Review(CLOSED.into())),
        Err(e) => return Err(e),
    };
    let Some(target) = target else {
        return Err(Error::Invalid("ancestor_id: choose the shared relative".into()));
    };
    ancestors::lock(&mut *conn, &[target]).await?;
    // 5. the target shows to the reviewer before anything about it answers: a hidden target, a
    // missing one and one the item does not offer give the same answer (round 2, finding 8)
    let compared = ctx.compare(&mut *conn, target).await?;
    let blind = match compared {
        Some(_) => None,
        None => restoration(&mut *conn, &ctx, target).await?,
    };
    if compared.is_none() && blind.is_none() {
        return Err(Error::Review(CLOSED.into()));
    }
    let stale = match binding {
        Some(None) => Some(KEEPS_LOCAL),
        Some(Some(bound)) if bound != target => Some(OTHER_SHARED),
        _ => None,
    };
    if let Some(reason) = stale {
        // M5: a stale target falls back to a new ancestor
        if resolve::mutant("M5") {
            let fresh: Uuid = sqlx::query_scalar(
                "insert into family_ancestor (household_id, created_by) values ($1, $2) returning id",
            )
            .bind(ctx.obs.household)
            .bind(user)
            .fetch_one(&mut *conn)
            .await?;
            let src_id = file_src(&mut *conn, &src_in, ctx.profile).await?;
            let member = publish(
                &mut *conn,
                &ctx.obs,
                ctx.profile,
                ctx.generation,
                fresh,
                &src_id,
                Some(user),
                Some(item.id),
                "person",
            )
            .await?;
            return Ok(vec![member]);
        }
        return Err(Error::Review(reason.into()));
    }
    let seen = seen?;
    if let Some((before, after)) = blind {
        // a restoration the reviewer approves without seeing the relative: no field is on offer,
        // and every authored choice stays (finding 5)
        if !parse_choices(edits)?.is_empty() {
            return Err(Error::Invalid("choices: a restoration offers no field".into()));
        }
        let end = endpoint(&mut *conn, ctx.profile, target).await?;
        let now = decision_digest(
            item.id,
            Some(target),
            binding,
            end,
            Some(before.token()),
            after.sensitive,
            true,
            &[],
        );
        let may_edit = ancestors::can_edit(&mut *conn, target, user).await?;
        precondition(
            seen,
            now,
            ctx.profile,
            &ctx.obs.relationship,
            &before,
            &after,
            false,
            may_edit,
            true,
        )?;
        let src_id = file_src(&mut *conn, &src_in, ctx.profile).await?;
        let member = publish(
            &mut *conn,
            &ctx.obs,
            ctx.profile,
            ctx.generation,
            target,
            &src_id,
            Some(user),
            Some(item.id),
            "person",
        )
        .await?;
        flag_conflicts(&mut *conn, ctx.obs.household, &[target]).await?;
        return Ok(vec![member]);
    }
    let Some((before, after, inputs_before, inputs_after)) = compared else {
        return Err(Error::Review(CLOSED.into()));
    };
    // 6. the state is the one the reviewer saw: the relative, the binding, the endpoint
    let end = endpoint(&mut *conn, ctx.profile, target).await?;
    let now = decision_digest(
        item.id,
        Some(target),
        binding,
        end,
        Some(before.token()),
        after.sensitive,
        false,
        &[],
    );
    // 7. a choice for each field on offer
    let offered = offered(&before, &after, &inputs_before, &inputs_after, &ctx.obs);
    let choices = parse_choices(edits)?;
    if let Some(stray) = choices.keys().find(|u| !offered.contains(*u)) {
        return Err(Error::Invalid(format!("choices: {stray} is not on offer")));
    }
    let mut ops: Vec<(Unit, Op)> = Vec::new();
    let mut takes: Vec<Unit> = Vec::new();
    let mut typed = BTreeSet::new();
    for unit in &offered {
        match choices.get(unit).unwrap_or(&Choice::Take) {
            Choice::Take => {
                if ctx.obs.facts.contains_key(unit) {
                    ops.push((unit.clone(), Op::Choose(ctx.obs.support.clone())));
                    takes.push(unit.clone());
                } else {
                    ops.push((unit.clone(), Op::Release));
                }
            }
            Choice::Keep => match before.facts.get(unit) {
                Some(v) => ops.push((unit.clone(), Op::Set(v.clone()))),
                None => ops.push((unit.clone(), Op::Clear)),
            },
            Choice::Value(v) => {
                ops.push((unit.clone(), Op::Set(typed_value(unit, v)?)));
                typed.insert(unit.clone());
            }
        }
    }
    // A restoration writes no authored change when the reviewer takes every field: the restored
    // version resolves to the file's values by itself, and every choice a person made stays
    // (#305 review, finding 5).
    let may_edit = ancestors::can_edit(&mut *conn, target, user).await?;
    let restoring = !may_edit && restores(&mut *conn, target, &ctx.obs, ctx.profile).await?;
    if restoring && ops.iter().all(|(_, op)| matches!(op, Op::Choose(_) | Op::Release)) {
        ops.clear();
    }
    // 8. each "take" shows the file's value; the result passes the one approval check, and what is
    // stored is what that check validated
    unchanged(seen, now)?;
    let (ops, result) = validated_ops(ctx.profile, &ctx.obs.relationship, &before, &inputs_after, ops, &typed)?;
    precondition(
        seen,
        now,
        ctx.profile,
        &ctx.obs.relationship,
        &before,
        &result,
        !ops.is_empty(),
        may_edit,
        restoring,
    )?;
    // a "take" stands only when the file's own support gives the value: another support with the
    // same value is not what the reviewer chose (#305 review round 4)
    let supports = supports_of(&result, &inputs_after);
    if let Some(unit) = takes.iter().find(|u| {
        result.facts.get(*u) != ctx.obs.facts.get(*u) || !supports.get(*u).is_some_and(|s| s.contains(&ctx.obs.support))
    }) {
        return Err(Error::Review(format!(
            "the file's {unit} cannot show: a newer version or a date rule wins; review the new diff"
        )));
    }
    // 9. binding, endpoint, publication and authored changes
    let src_id = file_src(&mut *conn, &src_in, ctx.profile).await?;
    let member = publish(
        &mut *conn,
        &ctx.obs,
        ctx.profile,
        ctx.generation,
        target,
        &src_id,
        Some(user),
        Some(item.id),
        "person",
    )
    .await?;
    if !ops.is_empty() {
        shared::author(
            &mut *conn,
            target,
            &shared::ChangeSet {
                actor: Some(user),
                review_item: Some(item.id),
                reason: Some("review"),
                ..shared::ChangeSet::default()
            },
            &ops,
        )
        .await?;
    }
    // Reconcile conflicts after final facts and links are in place, even when no authored ops were
    // written (publishing or making a link visible can expose an existing conflict on this profile).
    flag_conflicts(&mut *conn, ctx.obs.household, &[target]).await?;
    Ok(vec![member])
}

/// Keep the relative on this profile: the stream's binding becomes "local" (a binding to a shared
/// relative is retired first, so the next file of the stream stays here too), a standalone
/// observation keeps its local decision, and the v1.0.4 local relative is added. `binding` is the
/// binding the reviewer's digest was checked against, under the history head.
async fn keep_local(
    conn: &mut PgConnection,
    ctx: &Context,
    binding: Option<Option<Uuid>>,
    member: &MemberIn,
    src: &SrcIn,
    user: Uuid,
) -> Result<Vec<Uuid>> {
    if let (
        Some(Some(_)),
        Support::Stream {
            kind,
            ns,
            patient,
            resource,
        },
    ) = (binding, &ctx.obs.support)
    {
        sqlx::query(
            "update family_source_binding set retired_at = clock_timestamp()
             where profile_id = $1 and ns_kind = $2 and ns = $3 and patient = $4 and resource = $5
               and retired_at is null",
        )
        .bind(ctx.profile)
        .bind(kind.as_str())
        .bind(ns)
        .bind(patient)
        .bind(resource)
        .execute(&mut *conn)
        .await?;
    }
    bind(
        &mut *conn,
        ctx.obs.household,
        ctx.profile,
        &ctx.obs.support,
        None,
        Some(user),
    )
    .await?;
    let mut src = src.clone();
    src.actor_kind = "user".into();
    src.actor_id = Some(user);
    let committed = super::add(conn, member, &SrcRef::New(src), "person", None, None).await?;
    Ok(vec![committed.id])
}

/// Accept a `family_adopt` suggestion: share a local relative from a file with the shared relative
/// the item suggests (section 5.7, adopt). The supersession of the local row, the endpoint, the
/// publication and the stream's binding follow the same contract as a link approval (#305 review
/// round 2, finding 4): `edits.digest_seen` is the `digest` of the item's preview, which names the
/// relative as the reviewer saw it, the stream's binding and the profile's endpoint, including an
/// unlink (`relinks`), so a change meanwhile sends the item back with a 409 and an adoption that
/// would bring back an unlinked relative is one the reviewer saw and chose. The relative must show
/// to the approver, and a file that would change it, or change who may read it, needs one of its
/// editors ([`precondition`]).
pub async fn accept_adopt(
    conn: &mut PgConnection,
    item: &ReviewItem,
    user: Uuid,
    edits: Option<&Value>,
) -> Result<Vec<Uuid>> {
    let local = item
        .payload
        .get("member_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| Error::Review("the item names no relative".into()))?;
    let ctx = Context::load(&mut *conn, item, user).await?;
    let row = super::get(&mut *conn, local).await?.ok_or_else(ancestors::unknown)?;
    if row.ancestor_id.is_some() || row.status != "current" || row.profile_id != ctx.profile {
        return Err(Error::Lifecycle(ONLY_CURRENT_LOCAL.into()));
    }
    if !row.deceased {
        return Err(Error::Invalid(ONLY_DECEASED.into()));
    }
    // the history head is held (review::accept_in); then the document, then the ancestor
    let doc = locked_document(&mut *conn, ctx.obs.document).await?;
    if doc != Some(("active".into(), Some(ctx.profile))) {
        return Err(Error::Review(FILE_MOVED.into()));
    }
    if !ctx.viewer.opens.contains(&ctx.obs.document) {
        return Err(Error::AccessDenied {
            code: "forbidden".into(),
            message: CANNOT_OPEN_FILE.into(),
            allowed: Vec::new(),
        });
    }
    let Some(target) = ctx.suggested else {
        return Err(Error::Review("the item names no shared relative".into()));
    };
    ancestors::lock(&mut *conn, &[target]).await?;
    // the relative shows to the reviewer, or the preview offered to restore it, with no field on
    // offer ([`restoration`]): an adoption authors only a local generic restriction (which needs
    // an editor in `precondition`), so an unrestricted approval takes the restoration the preview
    // offered under the same limits as a link's (#305 review round 3, finding 2)
    let (before, mut after, blind) = match ctx.compare(&mut *conn, target).await? {
        Some((before, after, _, _)) => (before, after, false),
        None => match restoration(&mut *conn, &ctx, target).await? {
            Some((before, after)) => (before, after, true),
            None => return Err(Error::Review(CLOSED.into())),
        },
    };
    if row.restricted {
        after.sensitive = true;
    }
    let binding = open_binding(&mut *conn, ctx.profile, &ctx.obs.support).await?;
    match binding {
        Some(None) => return Err(Error::Review(KEEPS_LOCAL.into())),
        Some(Some(bound)) if bound != target => {
            return Err(Error::Review(OTHER_SHARED.into()));
        }
        _ => {}
    }
    let end = endpoint(&mut *conn, ctx.profile, target).await?;
    // the parent links the approval drops, planned under the profile lock the decision holds: a link
    // drawn after the preview that changes them sends the item back (#328 review round 14)
    let drops = adoption_drops(&mut *conn, item, ctx.profile, end.0).await?;
    let now = decision_digest(
        item.id,
        Some(target),
        binding,
        end,
        Some(before.token()),
        after.sensitive,
        blind,
        &drop_ids(drops.as_deref()),
    );
    let seen = digest_sent(edits)?;
    let may_edit = ancestors::can_edit(&mut *conn, target, user).await?;
    let restoring = blind || (!may_edit && restores(&mut *conn, target, &ctx.obs, ctx.profile).await?);
    // an adoption writes an authored change whenever it carries over a local generic restriction,
    // even if the shared relative is already sensitive through another profile's file
    precondition(
        seen,
        now,
        ctx.profile,
        &ctx.obs.relationship,
        &before,
        &after,
        row.restricted,
        may_edit,
        restoring,
    )?;
    let generation = placement(&mut *conn, ctx.obs.document, ctx.profile, Some(user)).await?;
    crate::lifecycle::lock_current(&mut *conn, super::TABLE, local).await?;
    crate::lifecycle::mark_superseded(&mut *conn, super::TABLE, local, Some("shared")).await?;
    let member = publish(
        &mut *conn,
        &ctx.obs,
        ctx.profile,
        generation,
        target,
        &row.src_id,
        Some(user),
        Some(item.id),
        "person",
    )
    .await?;
    if row.restricted {
        shared::author(
            &mut *conn,
            target,
            &shared::ChangeSet {
                actor: Some(user),
                src_id: Some(&row.src_id),
                source_member: Some(member),
                review_item: Some(item.id),
                reason: Some("shared"),
                sensitive: true,
            },
            &[(Unit::Restricted, Op::Set(Value::Bool(true)))],
        )
        .await?;
    }
    // the local row's profile documents and pedigree edges follow the relative, as a promotion's do
    // (#305 review round 6)
    let dropped = super::carry_relative(&mut *conn, ctx.profile, local, member, "shared").await?;
    // the parent links the adoption dropped because they would close a cycle stay on the item, so
    // the accept answer and the item itself say what the reviewer's approval removed (#328 review
    // round 5, Gemini 4)
    sqlx::query("update review_item set payload = payload || jsonb_build_object($2::text, $3::jsonb) where id = $1")
        .bind(item.id)
        .bind(DROPPED_EDGES)
        .bind(json!(dropped))
        .execute(&mut *conn)
        .await?;
    // Adoption publishes a file input onto target: reconcile conflict items with the final facts and links.
    flag_conflicts(&mut *conn, ctx.obs.household, &[target]).await?;
    Ok(vec![member])
}

/// The key of an accepted `family_adopt` item's payload that lists the parent links its adoption
/// dropped because they would close a cycle, and of its preview that lists those it would drop.
pub const DROPPED_EDGES: &str = "dropped_edges";

/// Whether the local relative named by a `family_adopt` item carries a generic restriction.
async fn adopt_restricted(conn: &mut PgConnection, item: &ReviewItem) -> Result<bool> {
    if item.kind != ADOPT {
        return Ok(false);
    }
    let Some(local) = item
        .payload
        .get("member_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
    else {
        return Ok(false);
    };
    Ok(
        sqlx::query_scalar::<_, bool>("select restricted from family_member where id = $1")
            .bind(local)
            .fetch_optional(conn)
            .await?
            .unwrap_or(false),
    )
}

/// The parent links adopting `item`'s local relative into `ancestor` would drop because they would
/// close a cycle: the profile's current endpoint of the ancestor keeps its own edges. None for an
/// item that is not an adoption; empty when the adoption makes a new endpoint, which has no edges.
async fn adoption_drops(
    conn: &mut PgConnection,
    item: &ReviewItem,
    profile: Uuid,
    endpoint: Option<Uuid>,
) -> Result<Option<Vec<FamilyEdge>>> {
    if item.kind != ADOPT {
        return Ok(None);
    }
    let local = item
        .payload
        .get("member_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok());
    let (Some(local), Some(endpoint)) = (local, endpoint) else {
        return Ok(Some(Vec::new()));
    };
    Ok(Some(
        super::edges_a_move_drops(&mut *conn, profile, local, endpoint).await?,
    ))
}

/// The ids of the parent links in an adoption's planned drops ([`adoption_drops`]), in plan order:
/// every one, shown or not, so the digest covers the whole plan.
fn drop_ids(drops: Option<&[FamilyEdge]>) -> Vec<Uuid> {
    drops.unwrap_or_default().iter().map(|e| e.id).collect()
}

/// Of an adoption's dropped parent links, the ones the reviewer sees, as the pedigree shows a link:
/// both of its members show to them ([`super::gate::hidden_among`] under their own grant), so a
/// link to a relative they may not see names neither the link nor that relative (#328 review round
/// 15). The one filter for every answer that lists drops: the preview and the approval's answer
/// ([`dropped_shown`]). The cycle check and the digest keep the whole plan. None for an item that
/// is not an adoption.
async fn drops_shown(
    conn: &mut PgConnection,
    viewer: &Viewer,
    drops: Option<&[FamilyEdge]>,
) -> Result<Option<Vec<Value>>> {
    let Some(drops) = drops else {
        return Ok(None);
    };
    let Some(own) = &viewer.own else {
        return Ok(Some(Vec::new()));
    };
    let ends: Vec<Uuid> = drops
        .iter()
        .flat_map(|e| std::iter::once(e.from_member_id).chain(e.to_member_id))
        .collect();
    let hidden = super::gate::hidden_among(&mut *conn, own, &ends, false).await?;
    let visible_edges: Vec<&FamilyEdge> = drops
        .iter()
        .filter(|e| !hidden.contains(&e.from_member_id) && e.to_member_id.is_none_or(|t| !hidden.contains(&t)))
        .collect();
    let visible_ids: BTreeSet<Uuid> = visible_edges
        .iter()
        .flat_map(|e| std::iter::once(e.from_member_id).chain(e.to_member_id))
        .collect();
    let mut names: BTreeMap<Uuid, Option<String>> = BTreeMap::new();
    for id in visible_ids {
        if let Some(member) = super::get(&mut *conn, id).await?
            && super::gate::sees(own, &member)
        {
            names.insert(id, member.display_name);
        }
    }
    Ok(Some(format_visible_drops(&visible_edges, &names)))
}

fn format_visible_drops(visible_edges: &[&FamilyEdge], names: &BTreeMap<Uuid, Option<String>>) -> Vec<Value> {
    visible_edges
        .iter()
        .filter(|e| names.contains_key(&e.from_member_id) && e.to_member_id.is_none_or(|t| names.contains_key(&t)))
        .map(|e| {
            json!({
                "id": e.id,
                "from_member_id": e.from_member_id,
                "from_name": names.get(&e.from_member_id).cloned().flatten(),
                "to_member_id": e.to_member_id,
                "to_name": e.to_member_id.and_then(|t| names.get(&t).cloned().flatten()),
                "relationship": e.relationship,
            })
        })
        .collect()
}

/// The ids of the parent links accepted adoption `item` dropped that `user` sees ([`drops_shown`]),
/// for the approval's answer. Empty for any other item.
pub async fn dropped_shown(conn: &mut PgConnection, item: &ReviewItem, user: Uuid) -> Result<Value> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "select (jsonb_array_elements_text(payload->$2))::uuid from review_item where id = $1 and kind = $3",
    )
    .bind(item.id)
    .bind(DROPPED_EDGES)
    .bind(ADOPT)
    .fetch_all(&mut *conn)
    .await?;
    let mut edges = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(edge) = super::get_edge(&mut *conn, id).await? {
            edges.push(edge);
        }
    }
    let Some(profile) = item.profile_id else {
        return Ok(json!([]));
    };
    let household: Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(profile)
        .fetch_one(&mut *conn)
        .await?;
    let viewer = Viewer::load(&mut *conn, user, household, Some(profile)).await?;
    let shown = drops_shown(&mut *conn, &viewer, Some(&edges))
        .await?
        .unwrap_or_default();
    Ok(Value::Array(shown.into_iter().map(|e| e["id"].clone()).collect()))
}

/// The observation a local relative from a file was read from, if the importer stored one.
pub async fn observation_of_member(conn: &mut PgConnection, member: Uuid) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "select o.id from family_member m join src s on s.id = m.src_id
         join family_source_observation o on o.document_id = s.document_id
          and o.received->>'resourceType' = m.fhir->>'resourceType' and o.received->>'id' = m.fhir->>'id'
         where m.id = $1 order by o.received_at limit 1",
    )
    .bind(member)
    .fetch_optional(conn)
    .await?)
}

/// After a file event or an authored change, bring each ancestor's `family_conflict` items in line
/// with its resolver: open one for an ancestor whose resolver reports a conflict nobody resolved, on
/// each profile that shows the ancestor and has none open (section 6), and close the open ones of an
/// ancestor whose resolver reports none ([`SETTLED`]: a correction in the family editor settled it).
/// An item stays open while any field still needs a decision. Deciding one of them closes the
/// others ([`DECIDED_ELSEWHERE`]). The one place an item's open state follows the resolver: every
/// writer of a file event or an authored change calls it (#328 review round 15).
pub async fn flag_conflicts(conn: &mut PgConnection, household: Uuid, ancestors_: &[Uuid]) -> Result<Vec<Uuid>> {
    let mut out = Vec::new();
    // an item whose profile stopped showing the relative closes first, so that profile is asked
    // again when it shows the relative once more
    for ancestor in ancestors_ {
        close_unshown_conflicts(&mut *conn, *ancestor).await?;
    }
    let resolved = shared::current(&mut *conn, ancestors_).await?;
    for (ancestor, (r, _)) in resolved {
        if r.conflicts.is_empty() {
            sqlx::query(
                "update review_item set status = 'rejected', decided_at = now(), decision_reason = $2
                  where kind = 'family_conflict' and status = 'open' and payload->>'ancestor_id' = $1::text",
            )
            .bind(ancestor)
            .bind(SETTLED)
            .execute(&mut *conn)
            .await?;
            continue;
        }
        // one item on every profile that shows the relative, so an editor who reads the files
        // through any of them can decide (#305 review round 4); a profile that already asks keeps
        // its item. A relative no profile shows has nobody to ask.
        let profiles: Vec<Uuid> = sqlx::query_scalar(
            "select distinct v.profile_id from family_link_visible v
              where v.ancestor_id = $1
                and not exists (select 1 from review_item i
                                 where i.kind = 'family_conflict' and i.status = 'open'
                                   and i.profile_id = v.profile_id
                                   and i.payload->>'ancestor_id' = $1::text)
              order by v.profile_id",
        )
        .bind(ancestor)
        .fetch_all(&mut *conn)
        .await?;
        let fields: Vec<String> = r.conflicts.iter().map(|c| c.unit.to_string()).collect();
        for profile in profiles {
            out.push(
                review::create_item(
                    &mut *conn,
                    &ReviewItemIn {
                        kind: CONFLICT.into(),
                        household_id: Some(household),
                        profile_id: Some(profile),
                        reasons: vec!["files disagree about a shared relative".into()],
                        payload: json!({"ancestor_id": ancestor, "fields": fields, "digest_seen": r.token()}),
                        ..ReviewItemIn::default()
                    },
                )
                .await?,
            );
        }
    }
    Ok(out)
}

/// The reason a conflict item closes when its relative's files no longer disagree: a person settled
/// the field outside the review queue, or the file behind one value left.
pub const SETTLED: &str = "the files no longer disagree";

/// The reason the other profiles' items about a conflict close when one of them is decided.
pub const DECIDED_ELSEWHERE: &str = "decided through another profile";

/// Resolve a `family_conflict` item: `choices` maps each field to `"keep"` or `{"value": v}`, one of
/// the values the preview offered, and `digest_seen` is the preview's `digest` (#305 review,
/// finding 6).
pub async fn accept_conflict(
    conn: &mut PgConnection,
    item: &ReviewItem,
    user: Uuid,
    edits: Option<&Value>,
) -> Result<Vec<Uuid>> {
    let (ancestor, household) = conflict_target(item)?;
    // the history head first: a conflict item may name no profile for review::accept_in to lock
    shared::lock_history(&mut *conn, household).await?;
    ancestors::lock(&mut *conn, &[ancestor]).await?;
    let viewer = Viewer::load(&mut *conn, user, household, item.profile_id).await?;
    let Some((now, loaded)) = conflict_shown(&mut *conn, &viewer, item, ancestor).await? else {
        return Err(Error::Review(CONFLICT_CLOSED.into()));
    };
    let seen = digest_sent(edits)?;
    let current = decision_digest(
        item.id,
        Some(ancestor),
        None,
        (None, false),
        Some(now.token()),
        false,
        false,
        &[],
    );
    // a stale decision goes back before its choices are read against values it never saw
    unchanged(seen, current)?;
    let choices = parse_choices(edits)?;
    if let Some(stray) = choices.keys().find(|u| now.conflict(u).is_none()) {
        return Err(Error::Invalid(format!("choices: {stray} is not on offer")));
    }
    let mut ops = Vec::new();
    let mut typed = BTreeSet::new();
    for c in &now.conflicts {
        match choices.get(&c.unit).unwrap_or(&Choice::Keep) {
            Choice::Value(v) => {
                let v = typed_value(&c.unit, v)?;
                if !c
                    .values
                    .iter()
                    .any(|o| shared::normalized_value(&c.unit, o.value.clone()) == v)
                {
                    return Err(Error::Invalid(format!(
                        "choices: {} takes one of the values on offer",
                        c.unit
                    )));
                }
                ops.push((c.unit.clone(), Op::Set(v)));
                typed.insert(c.unit.clone());
            }
            Choice::Keep | Choice::Take => match now.facts.get(&c.unit) {
                Some(v) => ops.push((c.unit.clone(), Op::Set(v.clone()))),
                None => ops.push((c.unit.clone(), Op::Clear)),
            },
        }
    }
    let relationship: String = sqlx::query_scalar(
        "select relationship from family_member where ancestor_id = $1 order by recorded_at, id limit 1",
    )
    .bind(ancestor)
    .fetch_optional(&mut *conn)
    .await?
    .unwrap_or_else(|| "GGRFTH".into());
    let profile = item.profile_id.unwrap_or_default();
    let (ops, result) = validated_ops(profile, &relationship, &now, &loaded.inputs, ops, &typed)?;
    let may_edit = ancestors::can_edit(&mut *conn, ancestor, user).await?;
    precondition(
        seen,
        current,
        profile,
        &relationship,
        &now,
        &result,
        !ops.is_empty(),
        may_edit,
        false,
    )?;
    if !ops.is_empty() {
        shared::author(
            &mut *conn,
            ancestor,
            &shared::ChangeSet {
                actor: Some(user),
                review_item: Some(item.id),
                reason: Some("conflict"),
                ..shared::ChangeSet::default()
            },
            &ops,
        )
        .await?;
    }
    // the same decision asked on the relative's other profiles is made
    let siblings: Vec<Uuid> = sqlx::query_scalar(
        "select id from review_item where kind = 'family_conflict' and status = 'open'
            and payload->>'ancestor_id' = $1::text and id <> $2",
    )
    .bind(ancestor)
    .bind(item.id)
    .fetch_all(&mut *conn)
    .await?;
    for sibling in siblings {
        close_item(&mut *conn, sibling, user, DECIDED_ELSEWHERE).await?;
    }
    Ok(vec![ancestor])
}

pub fn accept_boxed<'c>(
    conn: &'c mut PgConnection,
    item: &'c ReviewItem,
    user: Uuid,
    edits: Option<&'c Value>,
) -> futures::future::BoxFuture<'c, Result<Vec<Uuid>>> {
    Box::pin(accept(conn, item, user, edits))
}

pub fn accept_conflict_boxed<'c>(
    conn: &'c mut PgConnection,
    item: &'c ReviewItem,
    user: Uuid,
    edits: Option<&'c Value>,
) -> futures::future::BoxFuture<'c, Result<Vec<Uuid>>> {
    Box::pin(accept_conflict(conn, item, user, edits))
}

pub fn accept_adopt_boxed<'c>(
    conn: &'c mut PgConnection,
    item: &'c ReviewItem,
    user: Uuid,
    edits: Option<&'c Value>,
) -> futures::future::BoxFuture<'c, Result<Vec<Uuid>>> {
    Box::pin(accept_adopt(conn, item, user, edits))
}

const NO_KEY_UPDATE: crate::lock_set::RowMode = crate::lock_set::RowMode::NoKeyUpdate;

/// A placement's document `FOR NO KEY UPDATE`, through the lock primitive, with its status and owner;
/// None when the row is gone.
async fn locked_document(conn: &mut PgConnection, id: Uuid) -> Result<Option<(String, Option<Uuid>)>> {
    let locked = crate::lock_set::lock_document(&mut *conn, id, NO_KEY_UPDATE).await?;
    if matches!(locked, crate::lock_set::RowLock::Gone) {
        return Ok(None);
    }
    Ok(sqlx::query_as("select status, profile_id from document where id = $1")
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `choices` left out takes the defaults; present in another form than an object it is refused
    /// (#305 review round 4).
    #[test]
    fn choices_that_are_not_an_object_are_refused() {
        assert!(parse_choices(None).expect("none").is_empty());
        assert!(parse_choices(Some(&json!({}))).expect("left out").is_empty());
        assert!(parse_choices(Some(&json!({"choices": null}))).expect("null").is_empty());
        for wrong in [json!(["keep"]), json!("keep"), json!(1)] {
            let got = parse_choices(Some(&json!({"choices": wrong})));
            assert!(matches!(got, Err(Error::Invalid(_))), "{wrong}: {got:?}");
        }
        let one = parse_choices(Some(&json!({"choices": {"death": "keep"}}))).expect("an object");
        assert_eq!(one.into_values().collect::<Vec<_>>(), [Choice::Keep]);
    }

    /// A server that only restamps a resource keeps its content hash, with or without a `meta` of
    /// its own; a tag still changes it (#305 review round 4).
    #[test]
    fn a_restamp_keeps_the_content_hash() {
        let bare = json!({"resourceType": "FamilyMemberHistory", "id": "r", "status": "completed"});
        let mut stamped = bare.clone();
        stamped["meta"] = json!({"lastUpdated": "2026-01-01T00:00:00Z", "versionId": "7", "source": "#s"});
        assert_eq!(content_sha256(&stamped), content_sha256(&bare));
        let mut tagged = bare.clone();
        tagged["meta"] = json!({"tag": [{"system": ancestors::FHIR_TAG, "code": "t"}]});
        let mut tagged_stamped = tagged.clone();
        tagged_stamped["meta"]["lastUpdated"] = json!("2026-01-01T00:00:00Z");
        assert_eq!(content_sha256(&tagged_stamped), content_sha256(&tagged));
        assert_ne!(content_sha256(&tagged), content_sha256(&bare));
    }

    #[test]
    fn drops_shown_omits_edges_whose_endpoint_fails_visibility_recheck() {
        let profile = Uuid::new_v4();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let hidden = Uuid::new_v4();
        let edge = |from: Uuid, to: Option<Uuid>| FamilyEdge {
            id: Uuid::new_v4(),
            profile_id: profile,
            from_member_id: from,
            to_member_id: to,
            relationship: "FTH".into(),
            src_id: "src".into(),
            accepted_by: "person".into(),
            status: "current".into(),
            status_reason: None,
            supersedes: None,
            recorded_at: chrono::Utc::now(),
        };
        let kept = edge(a, Some(b));
        let dropped_from = edge(hidden, Some(a));
        let dropped_to = edge(a, Some(hidden));
        let kept_untargeted = edge(a, None);

        let mut names = BTreeMap::new();
        names.insert(a, Some("Ana".into()));
        names.insert(b, None);

        let shown = format_visible_drops(&[&kept, &dropped_from, &dropped_to, &kept_untargeted], &names);
        let ids: Vec<String> = shown
            .iter()
            .filter_map(|v| v["id"].as_str().map(str::to_string))
            .collect();
        assert_eq!(
            ids,
            vec![kept.id.to_string(), kept_untargeted.id.to_string()],
            "edges with an endpoint absent from names (failed gate::sees recheck) must be dropped: {shown:?}"
        );
        assert_eq!(shown[0]["from_name"], json!("Ana"));
        assert_eq!(shown[0]["to_name"], Value::Null);
    }
}
