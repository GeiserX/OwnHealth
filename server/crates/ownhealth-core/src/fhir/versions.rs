//! Identity and version resolution for FHIR imports and review decisions.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgConnection, types::Json};
use uuid::Uuid;

use crate::access::{Principal, lock_own_permission};
use crate::documents::{MOVED_WITH_DOCUMENT, RETRACTED_WITH_DOCUMENT};
use crate::error::{Error, Result};
use crate::lock_set::MAX_LOCK_ATTEMPTS;
use crate::review::ReviewItem;
use crate::review_locks::SOURCE_CHANGED;

pub struct ResourceIdentity<'a> {
    pub table: &'static str,
    pub tail: &'a str,
    pub resource: &'a Value,
    /// The name and code resolved through a Medication reference.
    pub medicine: Option<(&'a str, Option<&'a str>)>,
}

fn reference_pattern(tail: &str) -> String {
    format!(
        "%/{}",
        tail.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
    )
}

/// The name a resource is stored under: the last part of its reference, without the `#component1` of a
/// panel's row. A reference that ends with a tail always has the name of that tail.
pub fn name_of(reference: &str) -> &str {
    let last = reference.rsplit('/').next().unwrap_or(reference);
    last.split('#').next().unwrap_or(last)
}

/// The imports stored under one name, in any profile, and the open review items of one profile. They only
/// narrow a lookup: its own conditions still decide what counts.
#[derive(Default)]
pub struct StoredUnder {
    sources: Vec<String>,
    items: Vec<String>,
}

/// What is stored under each of `names`, read once for a whole file. No reference has an index, so a lookup
/// without this reads every import of the database. The answer holds until the import writes under the name.
/// A name that the database cannot hold is left out.
pub async fn stored_under(
    conn: &mut PgConnection,
    profile_id: Uuid,
    names: Vec<String>,
) -> Result<HashMap<String, StoredUnder>> {
    let mut found: HashMap<String, StoredUnder> = names
        .into_iter()
        .filter(|name| !name.contains('\0'))
        .map(|name| (name, StoredUnder::default()))
        .collect();
    let names: Vec<String> = found.keys().cloned().collect();
    let rows: Vec<(String, String, bool)> = sqlx::query_as(
        "with want as (select unnest($1::text[]) as name)
         select want.name, s.id, false from want
         join src s on split_part(split_part(s.import_ref, '/', -1), '#', 1) = want.name
         where s.kind = 'fhir_import'
         union all
         select want.name, ri.id::text, true from want join review_item ri
             on split_part(split_part(ri.payload->'src'->>'import_ref', '/', -1), '#', 1) = want.name
         where ri.profile_id = $2 and ri.status = 'open' and ri.kind in ('candidate_row', 'fhir_unmapped')",
    )
    .bind(names)
    .bind(profile_id)
    .fetch_all(conn)
    .await?;
    for (name, id, item) in rows {
        let under = found.entry(name).or_default();
        if item {
            under.items.push(id);
        } else {
            under.sources.push(id);
        }
    }
    Ok(found)
}

#[derive(Serialize, Deserialize)]
struct Issuer {
    patient: Option<String>,
    signer: Option<String>,
}

pub struct ImportSource {
    document_id: Uuid,
    bundle_key: Option<String>,
    issuer: Option<Json<Issuer>>,
    legacy_issuer: Option<String>,
}

impl ImportSource {
    pub async fn register(
        conn: &mut PgConnection,
        document_id: Uuid,
        bundle_key: &str,
        patient: Option<String>,
        signer: Option<&str>,
    ) -> Result<Self> {
        let issuer = Issuer {
            patient,
            signer: signer.map(str::to_owned),
        };
        // A replay can add provenance for its own bundle. The old flag stays for the files and open
        // items written before bundle provenance, and for the document kind filter. A signed
        // import also keeps provenance for committed facts after retraction clears the flags.
        let (issuer, legacy_issuer) = sqlx::query_as(
            "with registered as (
                update document set flags = flags ||
                   jsonb_build_object('fhir_issuer',
                       case when $4 then coalesce(flags->'fhir_issuer', 'null'::jsonb)
                            else coalesce(to_jsonb($3::jsonb->>'patient'), 'null'::jsonb) end,
                       'fhir_bundles', coalesce(flags->'fhir_bundles', '{}'::jsonb) ||
                           jsonb_build_object($2::text, coalesce(flags->'fhir_bundles'->$2, $3)))
                where id = $1
                returning flags->'fhir_bundles'->$2 as issuer, flags->>'fhir_issuer' as legacy_issuer
             ), signed as (
                insert into fhir_signed_bundle_issuer (document_id, bundle_key, issuer)
                select $1, $2, issuer from registered where $4 and issuer->>'signer' is not null
                on conflict do nothing
             )
             select issuer, legacy_issuer from registered",
        )
        .bind(document_id)
        .bind(bundle_key)
        .bind(Json(issuer))
        .bind(signer.is_some())
        .fetch_one(conn)
        .await?;
        Ok(Self {
            document_id,
            bundle_key: Some(bundle_key.to_string()),
            issuer,
            legacy_issuer,
        })
    }

    fn signer(&self) -> Option<&str> {
        self.issuer.as_ref().and_then(|i| i.signer.as_deref())
    }

    /// Signed resources share an issuer or identical content only with the same verified signer.
    /// For old cards the stored JWS hash is the proof that an issuer applies to this reference.
    fn comparable(&self, stored: &StoredSource) -> bool {
        // A replayed legacy card keeps the original unsigned matching rules.
        let registered = stored.issuer.as_ref().filter(|_| stored.bundle_key.is_some());
        match (self.signer(), registered) {
            (Some(signer), Some(issuer)) => issuer.signer.as_deref() == Some(signer),
            (Some(signer), None) => stored.bundle_key.is_none() && stored.card_signer.as_deref() == Some(signer),
            (None, Some(issuer)) => issuer.signer.is_none(),
            // A keyed source retracted before signer provenance was saved can still be recognized
            // as signed by its verified JWS hash. Its original patient key cannot be recovered.
            (None, None) => stored.bundle_key.is_none() || stored.card_signer.is_none(),
        }
    }

    fn patient(&self) -> Option<&str> {
        self.issuer
            .as_ref()
            .map_or(self.legacy_issuer.as_deref(), |i| i.patient.as_deref())
    }

    fn stored_patient<'a>(&self, stored: &'a StoredSource) -> Option<&'a str> {
        if self.signer().is_none() {
            return stored.legacy_issuer.as_deref();
        }
        // A verified replay can recover a legacy card's own patient key. It applies to that
        // card's hash, while unsigned imports and legacy decisions keep the document flag.
        stored
            .issuer
            .as_ref()
            .filter(|i| stored.bundle_key.is_some() || i.signer.as_deref() == self.signer())
            .map_or(stored.legacy_issuer.as_deref(), |i| i.patient.as_deref())
    }

    fn same_issuer(&self, stored: &StoredSource) -> bool {
        stored.document_id == Some(self.document_id)
            && (self.signer().is_none() || self.bundle_key == stored.issuer_bundle_key)
            || self.patient().is_some_and(|p| self.stored_patient(stored) == Some(p))
    }

    /// Whether both issuers are known and differ. A file that left no longer says who issued it.
    fn other_issuer(&self, stored: &StoredSource) -> bool {
        !self.same_issuer(stored) && self.patient().is_some() && self.stored_patient(stored).is_some()
    }

    fn matches_reference(&self, stored: &StoredSource, tail: &str, resource: &Value) -> bool {
        let Some(previous) = reference_bundle(&stored.import_ref, tail) else {
            return false;
        };
        if stored.bundle_key.as_deref().is_some_and(|key| key != previous) {
            return false;
        }
        if !tail.starts_with("Observation/") {
            return true;
        }
        // A legacy suffix can land inside a resource id that contains "/Observation/".
        if resource["id"]
            .as_str()
            .is_some_and(|id| Some(id) != stored.resource_id.as_deref())
        {
            return false;
        }
        // An ordinary export can rename its Bundle. Path-qualified Observation references
        // keep the entire bundle key, including when it had to be recovered from the reference.
        let incoming = self.bundle_key.as_deref();
        if previous.contains('/') || incoming.is_some_and(|key| key.contains('/')) {
            return incoming == Some(previous);
        }
        true
    }

    pub async fn pending(
        &self,
        conn: &mut PgConnection,
        profile_id: Uuid,
        tail: &str,
        resource: &Value,
        reviewed: bool,
        under: Option<&StoredUnder>,
    ) -> Result<bool> {
        if under.is_some_and(|under| under.items.is_empty()) {
            return Ok(false);
        }
        #[derive(sqlx::FromRow)]
        struct Pending {
            #[sqlx(flatten)]
            source: StoredSource,
            resource: Option<Value>,
        }
        let among = if under.is_some() {
            "and ri.id = any($5::uuid[])"
        } else {
            ""
        };
        let sql = format!(
            "select {SOURCE_COLUMNS}, upstream.fhir as resource
             from review_item ri left join document d on d.id = ri.document_id
             cross join lateral (select ri.document_id, ri.payload->'src'->>'import_ref' as import_ref,
                 ri.payload->'src'->>'fhir_bundle_key' as fhir_bundle_key) s
             cross join lateral (select coalesce(ri.payload->'observation'->'fhir',
                 ri.payload->'record'->'fhir', ri.payload->'member'->'fhir', ri.payload->'resource') as fhir) upstream
             {SOURCE_ISSUER_JOINS}
             where ri.profile_id = $1 and ri.status = 'open'
                and ri.kind in ('candidate_row', 'fhir_unmapped') and s.import_ref like $2
                and (not $3 or ri.document_id = $4) {among}"
        );
        let mut query = sqlx::query_as::<_, Pending>(AssertSqlSafe(sql.as_str()))
            .bind(profile_id)
            .bind(reference_pattern(tail))
            .bind(reviewed)
            .bind(self.document_id);
        if let Some(under) = under {
            query = query.bind(&under.items);
        }
        let pending = query.fetch_all(conn).await?;
        Ok(pending.iter().any(|item| {
            let source = &item.source;
            self.matches_reference(source, tail, resource)
                && self.comparable(source)
                && (self.same_issuer(source)
                    || self.signer().is_some()
                        && source.document_id == Some(self.document_id)
                        && item.resource.as_ref() == Some(resource))
        }))
    }
}

// Read IDs as text for both open and committed resources. Numeric IDs can share a citation
// with their string form.
const SOURCE_COLUMNS: &str =
    "s.document_id, s.import_ref, s.fhir_bundle_key as bundle_key, d.flags->>'fhir_issuer' as legacy_issuer,
     upstream.fhir->>'id' as resource_id, source_bundle.key as issuer_bundle_key, verified_card.signer as card_signer,
     coalesce(signed.issuer, d.flags->'fhir_bundles'->source_bundle.key) as issuer";

// A legacy citation supplies the bundle key only when the stored verified JWS hash confirms it.
// The signed issuer survives retraction even when the document's import flags are cleared.
const SOURCE_ISSUER_JOINS: &str = "left join lateral (
     select 'shc-' || left(card->>'jws', 16) as bundle_key, card->>'iss' as signer
     from jsonb_array_elements(
         case when jsonb_typeof(d.flags->'shc') = 'array' then d.flags->'shc' else '[]'::jsonb end
     ) card where coalesce(s.fhir_bundle_key, split_part(s.import_ref, '/', 1)) =
          'shc-' || left(card->>'jws', 16) limit 1
 ) verified_card on true
 cross join lateral (select coalesce(s.fhir_bundle_key, verified_card.bundle_key) as key) source_bundle
 left join fhir_signed_bundle_issuer signed
    on signed.document_id = s.document_id and signed.bundle_key = source_bundle.key";

#[derive(sqlx::FromRow)]
struct StoredSource {
    document_id: Option<Uuid>,
    import_ref: String,
    bundle_key: Option<String>,
    issuer_bundle_key: Option<String>,
    issuer: Option<Json<Issuer>>,
    legacy_issuer: Option<String>,
    card_signer: Option<String>,
    resource_id: Option<String>,
}

fn reference_bundle<'a>(reference: &'a str, tail: &str) -> Option<&'a str> {
    reference.strip_suffix(tail)?.strip_suffix('/')
}

fn bundle_tail<'a>(reference: &'a str, bundle: &str) -> Option<&'a str> {
    reference.strip_prefix(bundle)?.strip_prefix('/')
}

/// A review source written before the bundle key was stored can still find the whole Observation
/// id in its received JSON. The suffix distinguishes independently stored panel components.
pub fn observation_tail<'a>(
    reference: &'a str,
    bundle: Option<&str>,
    resource: &Value,
) -> Option<std::borrow::Cow<'a, str>> {
    if let Some(key) = bundle {
        return bundle_tail(reference, key).map(std::borrow::Cow::Borrowed);
    }
    let (_, last) = reference.rsplit_once("/Observation/")?;
    if let Some(id) = resource["id"].as_str().filter(|id| !id.is_empty()) {
        let tail = format!("Observation/{id}");
        if reference.strip_suffix(&tail).is_some_and(|p| p.ends_with('/')) {
            return Some(tail.into());
        }
        if let Some((_, component)) = last.rsplit_once("#component")
            && component.parse::<usize>().is_ok()
        {
            let tail = format!("{tail}#component{component}");
            if reference.strip_suffix(&tail).is_some_and(|p| p.ends_with('/')) {
                return Some(tail.into());
            }
        }
    }
    // An id-less resource used a hash with no path.
    Some(format!("Observation/{last}").into())
}

/// SQL for whether the reason in `column` says that the file left, not that a person decided about
/// this row or item. A retraction gives its rows the reason typed for the file after a fixed start, and
/// its review items the fixed part alone.
fn left_with_file(column: &str) -> String {
    let retracted = RETRACTED_WITH_DOCUMENT.trim_end_matches([':', ' ']);
    format!(
        "(coalesce({column}, '') in ('{MOVED_WITH_DOCUMENT}', '{retracted}')
          or starts_with(coalesce({column}, ''), '{RETRACTED_WITH_DOCUMENT}'))"
    )
}

/// The live row of each imported row of `table` with this reference, and the import it comes from. A
/// correction keeps its own source, so the walk goes forward from the matching imports through the
/// corrections made on them; it starts from the matches, not from every row of the profile. A later
/// import of the chain is a match of its own and ends the walk. `among` narrows the imports to start from.
fn corrected_upstream(table: &str, among: &str) -> String {
    let columns = match table {
        // an observation exports a resource built from the row; the one its source sent is kept as
        // `source_fhir` (rows stored before migration 1804 export what arrived)
        "observation" => "coalesce(o.source_fhir, o.fhir) as fhir",
        "medication_statement" => "o.fhir, o.name, o.code",
        _ => "o.fhir",
    };
    // a relative linked to a shared one is no local version of the import: its files go to the shared one
    let local = |alias: &str| {
        if table == crate::family::TABLE {
            format!(" and {alias}.ancestor_id is null")
        } else {
            String::new()
        }
    };
    let (origin_local, next_local) = (local("o"), local("n"));
    format!(
        "join (
    with recursive version(origin, id, status) as (
        select o.id, o.id, o.status from src origin_src join {table} o on o.src_id = origin_src.id
        where origin_src.kind = 'fhir_import' and origin_src.import_ref like $2 and o.profile_id = $1{origin_local}
          {among}
        union all
        select v.origin, n.id, n.status from version v join {table} n on n.supersedes = v.id
        join src own on own.id = n.src_id
        where v.status = 'superseded' and own.kind <> 'fhir_import' and n.profile_id = $1{next_local}
    )
    select v.id as live_id, o.id, o.src_id, {columns}
    from version v join {table} o on o.id = v.origin
 ) upstream on upstream.live_id = f.id"
    )
}

/// Whether a person already declined to replace the result `current` with exactly this `resource`. An
/// item that closed because its file left was not answered, and one from a file whose patient did not
/// match may have been declined for that alone.
pub async fn declined_update(
    conn: &mut PgConnection,
    profile_id: Uuid,
    current: Uuid,
    resource: &Value,
) -> Result<bool> {
    let closed_with_file = left_with_file("decision_reason");
    let sql = format!(
        "select exists (select 1 from review_item where profile_id = $1 and kind = 'candidate_row'
            and status in ('dismissed', 'rejected') and payload->>'supersedes' = $2
            and payload->'observation'->'fhir' = $3 and not {closed_with_file}
            and not reasons && array['identity_mismatch', 'identity_missing'])"
    );
    Ok(sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(current.to_string())
        .bind(resource)
        .fetch_one(conn)
        .await?)
}

#[derive(sqlx::FromRow)]
pub struct ResourceVersion {
    pub id: Uuid,
    pub same_json: bool,
    #[sqlx(skip)]
    pub same_issuer: bool,
    /// Known to come from another issuer. Neither this nor `same_issuer` when one of the two is not known.
    #[sqlx(skip)]
    pub other_issuer: bool,
    #[sqlx(flatten)]
    source: StoredSource,
    sensitive: bool,
    category: Option<String>,
    /// A result a person withdrew: no longer shown, and still known, so a new copy never restores it.
    withdrawn: bool,
    /// A person withdrew this result, or corrected this row, since it was imported. Always false for a visit
    /// and a health log entry.
    pub decided: bool,
    /// The live version is a person's correction of the imported row, in every table. A withdrawn one is none.
    corrected: bool,
}

/// The stored versions an incoming resource is compared with, live ones before withdrawn ones. `under` is
/// what [`stored_under`] found for its name; None looks through every import.
pub async fn resource_versions(
    conn: &mut PgConnection,
    profile_id: Uuid,
    incoming: &ImportSource,
    identity: &ResourceIdentity<'_>,
    lock: bool,
    under: Option<&StoredUnder>,
) -> Result<Vec<ResourceVersion>> {
    if under.is_some_and(|under| under.sources.is_empty()) {
        return Ok(Vec::new());
    }
    let table = identity.table;
    let category = if table == "observation" {
        "f.category"
    } else if table == crate::family::TABLE
        || crate::records::KINDS.iter().any(|(_, t)| *t == table)
        || crate::health_log::kind_for_table(table).is_some()
    {
        "null::text"
    } else {
        return Err(Error::Invalid(format!("unknown FHIR projection table {table}")));
    };
    let log = crate::health_log::kind_for_table(table);
    let same_medicine = if identity.medicine.is_some() && table == "dose_event" {
        " and coalesce(received.data->>'medicine', upstream.medicine) = $4 and $5::text is null"
    } else if identity.medicine.is_some() {
        " and coalesce(received.data->>'name', upstream.name) = $4
          and (case when received.data->>'name' is not null then received.data->>'code' else upstream.code end)
              is not distinct from $5"
    } else {
        ""
    };
    let row_lock = if lock { " for update of f" } else { "" };
    // An imported relative stays local to its profile.
    let shared_fence = if table == crate::family::TABLE {
        " and f.ancestor_id is null"
    } else {
        ""
    };
    // the last parameter, after the two of a medicine
    let among = |alias: &str| match (under, &identity.medicine) {
        (None, _) => String::new(),
        (Some(_), None) => format!("and {alias}.id = any($4)"),
        (Some(_), Some(_)) => format!("and {alias}.id = any($6)"),
    };
    let known_source = among("s");
    // A manual visit or health log edit keeps its own source. The nearest imported ancestor supplies the
    // upstream identity and received content, while the current row remains the correction target.
    let upstream = if table == "encounter" || log.is_some() {
        let medicine = if table == "dose_event" { ", origin.medicine" } else { "" };
        format!(
            "join lateral (
            with recursive lineage(id, src_id, fhir, supersedes) as (
                select f.id, f.src_id, f.fhir, f.supersedes
                union all
                select p.id, p.src_id, p.fhir, p.supersedes
                from lineage l join src previous on previous.id = l.src_id
                join {table} p on p.id = l.supersedes
                where previous.kind <> 'fhir_import' and p.profile_id = $1 and p.status = 'superseded'
            )
            select l.id, l.src_id, l.fhir{medicine} from lineage l join src proof on proof.id = l.src_id
            join {table} origin on origin.id = l.id
            where proof.kind = 'fhir_import'
         ) upstream on true"
        )
    } else {
        corrected_upstream(table, &among("origin_src"))
    };
    let labels = log.map_or_else(|| "f.sensitivity".into(), |spec| spec.sensitivity_sql("f"));
    let (known, withdrawn, decided) = if log.is_some() {
        (
            "f.status in ('current', 'provisional', 'retracted')".to_string(),
            "false",
            "false",
        )
    } else if table == "observation" {
        let gone = left_with_file("f.status_reason");
        (
            format!("(f.status in ('current', 'provisional') or f.status = 'retracted' and not {gone})"),
            "f.status = 'retracted'",
            "f.status = 'retracted' or upstream.id <> f.id",
        )
    } else {
        let decided = if table == "encounter" {
            "false"
        } else {
            "upstream.id <> f.id"
        };
        ("f.status in ('current', 'provisional')".to_string(), "false", decided)
    };
    // An accepted review item keeps the received version even if approval rewrote the FHIR.
    let sql = format!(
        "select f.id, coalesce(coalesce(nullif(received.data->'fhir', 'null'::jsonb), upstream.fhir) = $3
                  {same_medicine}, false) as same_json,
         {SOURCE_COLUMNS},
         cardinality({labels}) > 0 as sensitive, {category} as category, {withdrawn} as withdrawn,
         {decided} as decided, f.status <> 'retracted' and upstream.id <> f.id as corrected
         from {table} f {upstream} join src s on s.id = upstream.src_id left join document d on d.id = s.document_id
         {SOURCE_ISSUER_JOINS}
         left join lateral (
            select coalesce(r.payload->'observation', r.payload->'record', r.payload->'member') as data
            from review_item r
            where s.actor_kind = 'user' and r.document_id = s.document_id
              and r.kind in ('candidate_row', 'fhir_unmapped') and r.status = 'accepted'
              and r.payload->'src'->>'import_ref' = s.import_ref and upstream.id = any(r.result_ids)
            limit 1
         ) received on true
         where f.profile_id = $1 and s.kind = 'fhir_import' and {known}
            and s.import_ref like $2{shared_fence} {known_source}
         order by withdrawn, f.recorded_at desc, f.id{row_lock}"
    );
    let mut query = sqlx::query_as::<_, ResourceVersion>(AssertSqlSafe(sql.as_str()))
        .bind(profile_id)
        .bind(reference_pattern(identity.tail))
        .bind(identity.resource);
    if let Some((name, code)) = identity.medicine {
        query = query.bind(name).bind(code);
    }
    if let Some(under) = under {
        query = query.bind(&under.sources);
    }
    let mut candidates = query.fetch_all(conn).await?;
    candidates.retain_mut(|candidate| {
        let stored = &candidate.source;
        if !incoming.matches_reference(stored, identity.tail, identity.resource) || !incoming.comparable(stored) {
            return false;
        }
        candidate.same_issuer = incoming.same_issuer(stored);
        candidate.other_issuer = incoming.other_issuer(stored);
        true
    });
    Ok(candidates)
}

/// Callers must already hold the `profile` row lock in the strongest mode the transaction will need
/// (`lock_profile_for_update` or `lock_profile_for_share`) before calling `lock_versions`.
pub async fn lock_versions(conn: &mut PgConnection, profile_id: Uuid) -> Result<()> {
    // Concurrent imports and approvals must see each other's committed versions, including
    // when both start with no current row. One lock per profile covers the whole bundle.
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("ownhealth.fhir_versions:{profile_id}"))
        .execute(conn)
        .await?;
    Ok(())
}

/// The code of the refusal to replace a person's correction that the item does not name.
pub const CORRECTED_BY_PERSON: &str = "corrected_by_person";

/// Its message. The card of a reviewed file's row shows neither the saved version nor its correction.
const CORRECTED_BY_PERSON_MESSAGE: &str = "A person corrected the saved version of this entry, so nothing was stored. \
     To keep the correction, reject this row. To store this row instead, withdraw the corrected entry first, then \
     accept the row.";

pub enum Version {
    Unchanged,
    Changed(Uuid),
    New,
}

/// The upstream identity of a held result that a FHIR or C-CDA file sent: the tail of its reference and the
/// resource as received. The reference distinguishes components of the same received resource.
pub(crate) fn received_identity(payload: &Value) -> Option<(std::borrow::Cow<'_, str>, &Value)> {
    let src = &payload["src"];
    if src["kind"] != "fhir_import" {
        return None;
    }
    let resource = Some(&payload["observation"]["fhir"]).filter(|r| r["resourceType"] == "Observation")?;
    let tail = observation_tail(src["import_ref"].as_str()?, src["fhir_bundle_key"].as_str(), resource)?;
    Some((tail, resource))
}

/// The import an item of a reviewed file came from. None for any other file: its import compared the
/// versions already.
async fn reviewed_source(
    conn: &mut PgConnection,
    item: &ReviewItem,
    identity: &ResourceIdentity<'_>,
) -> Result<Option<ImportSource>> {
    let Some(document_id) = item.document_id else {
        return Ok(None);
    };
    let src = &item.payload["src"];
    let bundle_key = src["fhir_bundle_key"].as_str();
    let observation_reference = src["import_ref"].as_str().filter(|_| identity.table == "observation");
    let source: Option<(Option<Json<Issuer>>, Option<String>)> = sqlx::query_as(
        "select flags->'fhir_bundles'->$2::text, flags->>'fhir_issuer' from document
         where id = $1 and flags->'reviewed_ingest' = 'true'::jsonb",
    )
    .bind(document_id)
    .bind(bundle_key)
    .fetch_optional(conn)
    .await?;
    Ok(source.map(|(issuer, legacy_issuer)| ImportSource {
        document_id,
        bundle_key: bundle_key
            .or_else(|| reference_bundle(observation_reference?, identity.tail))
            .map(str::to_owned),
        issuer,
        legacy_issuer,
    }))
}

/// The stored results an accept of `item` may replace, for its lock plan: read without a lock and
/// without the reviewer's rights, so it can name more than [`reviewed_version`] chooses from.
pub(crate) async fn reviewed_candidates(conn: &mut PgConnection, item: &ReviewItem) -> Result<Vec<Uuid>> {
    let (Some((tail, resource)), Some(profile_id)) = (received_identity(&item.payload), item.profile_id) else {
        return Ok(Vec::new());
    };
    let identity = ResourceIdentity {
        table: "observation",
        tail: &tail,
        resource,
        medicine: None,
    };
    let Some(incoming) = reviewed_source(&mut *conn, item, &identity).await? else {
        return Ok(Vec::new());
    };
    let versions = resource_versions(conn, profile_id, &incoming, &identity, false, None).await?;
    Ok(versions.into_iter().filter(|v| v.same_issuer).map(|v| v.id).collect())
}

/// [`resource_versions`] with every row locked, so none of them changes until the transaction ends. A read
/// that waits for a correction drops the corrected row and cannot see the new one, which was stored after
/// the statement began. So the rows are read again without a lock, and must be the ones held. Two locked
/// reads would not do: both miss a result that is corrected again while the second one waits.
/// The caller holds the profile version lock, so no import or approval adds a row meanwhile.
async fn held_versions(
    conn: &mut PgConnection,
    profile_id: Uuid,
    incoming: &ImportSource,
    identity: &ResourceIdentity<'_>,
) -> Result<Vec<ResourceVersion>> {
    let rows = |versions: &[ResourceVersion]| {
        let mut rows: Vec<(Uuid, bool)> = versions.iter().map(|v| (v.id, v.withdrawn)).collect();
        rows.sort_unstable();
        rows
    };
    for _ in 0..MAX_LOCK_ATTEMPTS {
        let held = resource_versions(&mut *conn, profile_id, incoming, identity, true, None).await?;
        let stored = resource_versions(&mut *conn, profile_id, incoming, identity, false, None).await?;
        if rows(&held) == rows(&stored) {
            return Ok(held);
        }
    }
    Err(Error::Lifecycle(SOURCE_CHANGED.into()))
}

/// Resolve identity only at review time and only against versions the reviewer can read.
/// The caller holds the profile version lock so concurrent decisions also see newly added facts.
///
/// The item does not name the version it would replace, so its reviewer never saw it. When that version is a
/// correction by a person, the approval is refused with [`CORRECTED_BY_PERSON`]. The same content as the source
/// sent before stays `Unchanged`, and the correction stands.
pub async fn reviewed_version(
    conn: &mut PgConnection,
    item: &ReviewItem,
    user_id: Uuid,
    identity: &ResourceIdentity<'_>,
    edited: bool,
) -> Result<Version> {
    let (Some(household_id), Some(profile_id)) = (item.household_id, item.profile_id) else {
        return Ok(Version::New);
    };
    let observation_reference = item.payload["src"]["import_ref"]
        .as_str()
        .filter(|_| identity.table == "observation");
    let Some(incoming) = reviewed_source(&mut *conn, item, identity).await? else {
        return Ok(Version::New);
    };
    let permission = lock_own_permission(conn, &Principal::session(user_id, household_id), profile_id).await?;
    let candidates = held_versions(conn, profile_id, &incoming, identity).await?;
    let mut exact = Vec::new();
    let mut reexports = Vec::new();
    for candidate in candidates {
        // A person approves this item, so it may store a result again that was withdrawn before.
        if !candidate.same_issuer || candidate.withdrawn {
            continue;
        }
        let scope = candidate
            .category
            .as_deref()
            .map_or("read:records", crate::observations::category_scope);
        if !permission.has(scope) || candidate.sensitive && !permission.may_read_sensitive(scope) {
            continue;
        }
        if let Some(source) = candidate.source.document_id
            && !crate::documents::file_opens(conn, &permission, source).await?
        {
            continue;
        }
        if observation_reference == Some(candidate.source.import_ref.as_str()) {
            exact.push(candidate);
        } else {
            reexports.push(candidate);
        }
    }
    let matches = if exact.is_empty() { &reexports } else { &exact };
    if matches.iter().any(|c| c.same_json && !edited) {
        return Ok(Version::Unchanged);
    }
    if let Some(candidate) = matches.first()
        && (observation_reference.is_none() || !exact.is_empty() || matches.len() == 1)
    {
        if candidate.corrected {
            return Err(Error::coded(
                CORRECTED_BY_PERSON,
                CORRECTED_BY_PERSON_MESSAGE,
                json!({}),
                true,
            ));
        }
        return Ok(Version::Changed(candidate.id));
    }
    Ok(Version::New)
}
