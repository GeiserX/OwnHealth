//! Identity and version resolution for FHIR imports and review decisions.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{AssertSqlSafe, PgConnection, types::Json};
use uuid::Uuid;

use crate::access::{Principal, lock_own_permission};
use crate::documents::{MOVED_WITH_DOCUMENT, RETRACTED_WITH_DOCUMENT};
use crate::error::{Error, Result};
use crate::lifecycle::labels_added;
use crate::review::ReviewItem;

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
        let same_document = stored.document_id == Some(self.document_id);
        same_document && (self.signer().is_none() || self.bundle_key == stored.issuer_bundle_key)
            || self
                .patient()
                .is_some_and(|patient| self.stored_patient(stored) == Some(patient))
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
    ) -> Result<bool> {
        #[derive(sqlx::FromRow)]
        struct Pending {
            #[sqlx(flatten)]
            source: StoredSource,
            resource: Option<Value>,
        }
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
                and (not $3 or ri.document_id = $4)"
        );
        let pending: Vec<Pending> = sqlx::query_as(AssertSqlSafe(sql.as_str()))
            .bind(profile_id)
            .bind(reference_pattern(tail))
            .bind(reviewed)
            .bind(self.document_id)
            .fetch_all(conn)
            .await?;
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

/// SQL for whether the reason in `column` says that the file left, not that a person decided about this row or
/// item. A retraction gives its rows the reason typed for the file after a fixed start, and its review items the
/// fixed part alone.
fn left_with_file(column: &str) -> String {
    let retracted = RETRACTED_WITH_DOCUMENT.trim_end_matches([':', ' ']);
    format!(
        "(coalesce({column}, '') in ('{MOVED_WITH_DOCUMENT}', '{retracted}')
          or starts_with(coalesce({column}, ''), '{RETRACTED_WITH_DOCUMENT}'))"
    )
}

#[derive(sqlx::FromRow)]
pub struct ResourceVersion {
    pub id: Uuid,
    pub same_json: bool,
    /// Withdrawn. [`resource_versions`] finds a health log entry then too, whoever withdrew it, and
    /// [`withdrawn_versions`] finds what a person withdrew.
    retracted: bool,
    /// A version that was withdrawn, and that a later one follows. An update cannot come after it.
    pub replaced: bool,
    #[sqlx(skip)]
    pub same_issuer: bool,
    /// Known to come from another issuer. Neither this nor `same_issuer` when one of the two is not known.
    #[sqlx(skip)]
    pub other_issuer: bool,
    /// A reader sees it.
    on_file: bool,
    /// When it was withdrawn because its file left. Only [`left_with_its_file`] asks.
    left_at: Option<DateTime<Utc>>,
    #[sqlx(flatten)]
    source: StoredSource,
    labels: Vec<String>,
    /// A relative under the generic restriction ([`crate::family::RESTRICTED`]).
    restricted: bool,
    category: Option<String>,
}

/// Which of the stored versions of a resource to find.
#[derive(Clone, Copy, PartialEq)]
enum Find {
    /// The ones that a reader sees, and of a health log entry the withdrawn ones too.
    OnFile,
    /// The ones that a person withdrew.
    Withdrawn,
    /// Every one, also the ones that a later version replaced.
    Any,
}

pub async fn resource_versions(
    conn: &mut PgConnection,
    profile_id: Uuid,
    incoming: &ImportSource,
    identity: &ResourceIdentity<'_>,
    lock: bool,
) -> Result<Vec<ResourceVersion>> {
    stored_versions(conn, profile_id, incoming, identity, lock, Find::OnFile).await
}

/// The stored versions of a result, a record or a relative that a person withdrew, newest first. A corrected one
/// counts as the version it was imported as. A row that left with its file is not among them: it comes back with a
/// file that holds it. None for a health log entry, which [`resource_versions`] finds.
pub async fn withdrawn_versions(
    conn: &mut PgConnection,
    profile_id: Uuid,
    incoming: &ImportSource,
    identity: &ResourceIdentity<'_>,
    lock: bool,
) -> Result<Vec<ResourceVersion>> {
    if crate::health_log::kind_for_table(identity.table).is_some() {
        return Ok(Vec::new());
    }
    stored_versions(conn, profile_id, incoming, identity, lock, Find::Withdrawn).await
}

/// The sensitive labels of this very resource, if it was on file until its file left and nothing happened to it since:
/// its newest stored version is the same, and left with its file. The version that comes back keeps them, because the
/// resource itself may come without the ones an earlier version had. None when a person withdrew or corrected it, when
/// it or a later version is on file, and when it was never stored. A version known to come from another issuer does
/// not count, unless it is on file and the same. None for a health log entry, whose withdrawal counts for good
/// ([`resource_versions`]).
///
/// None also for a relative whose generic restriction the resource itself does not carry. The row would store the
/// resource with the mark, and the next export would then look changed.
///
/// None also when a review item asks about this very resource, or when a person declined it after it left. For a file
/// that is known to be the person's (`matched`), an item from a file that was not does not count: the question, and
/// a no to it, can be about whose the file is.
pub async fn left_with_its_file(
    conn: &mut PgConnection,
    profile_id: Uuid,
    incoming: &ImportSource,
    identity: &ResourceIdentity<'_>,
    matched: bool,
) -> Result<Option<Vec<String>>> {
    if crate::health_log::kind_for_table(identity.table).is_some() {
        return Ok(None);
    }
    let versions = stored_versions(conn, profile_id, incoming, identity, false, Find::Any).await?;
    if versions
        .iter()
        .any(|version| version.on_file && (version.same_json || !version.other_issuer))
    {
        return Ok(None);
    }
    let newest = versions.into_iter().find(|version| !version.other_issuer);
    let Some((left_at, labels)) = newest
        .filter(|version| version.same_json && (!version.restricted || crate::family::restricted(identity.resource)))
        .and_then(|version| Some((version.left_at?, version.labels)))
    else {
        return Ok(None);
    };
    let sql = format!(
        "select exists (select 1 from review_item where profile_id = $1 and kind in ('candidate_row', 'fhir_unmapped')
            and payload->'src'->>'import_ref' like $2
            and coalesce(payload->'observation', payload->'record', payload->'member')->'fhir' = $3
            and ($4::text is null
                 or payload->'record'->>'name' = $4 and payload->'record'->>'code' is not distinct from $5::text)
            and (status = 'open' or status in ('dismissed', 'rejected') and decided_at > $6 and not {})
            and not ($7 and reasons && array['identity_mismatch', 'identity_missing']))",
        left_with_file("decision_reason")
    );
    let (name, code) = identity.medicine.unzip();
    let asked: bool = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(reference_pattern(identity.tail))
        .bind(identity.resource)
        .bind(name)
        .bind(code.flatten())
        .bind(left_at)
        .bind(matched)
        .fetch_one(conn)
        .await?;
    Ok((!asked).then_some(labels))
}

/// Whether a person was asked already to store exactly this resource after the version `withdrawn`: the question is
/// open, or they declined it. An item that closed because its file left was not answered, and one from a file whose
/// patient did not match may have been declined for that alone.
pub async fn asked_after_withdrawal(
    conn: &mut PgConnection,
    profile_id: Uuid,
    withdrawn: Uuid,
    identity: &ResourceIdentity<'_>,
) -> Result<bool> {
    let closed_with_file = left_with_file("decision_reason");
    let same_medicine = if identity.medicine.is_some() {
        " and payload->'record'->>'name' = $4 and payload->'record'->>'code' is not distinct from $5"
    } else {
        ""
    };
    let sql = format!(
        "select exists (select 1 from review_item where profile_id = $1 and kind in ('candidate_row', 'fhir_unmapped')
            and payload->>'supersedes' = $2
            and coalesce(payload->'observation', payload->'record', payload->'member')->'fhir' = $3{same_medicine}
            and (status = 'open' or status in ('dismissed', 'rejected') and not {closed_with_file}
                 and not reasons && array['identity_mismatch', 'identity_missing']))"
    );
    let mut query = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(withdrawn.to_string())
        .bind(identity.resource);
    if let Some((name, code)) = identity.medicine {
        query = query.bind(name).bind(code);
    }
    Ok(query.fetch_one(conn).await?)
}

async fn stored_versions(
    conn: &mut PgConnection,
    profile_id: Uuid,
    incoming: &ImportSource,
    identity: &ResourceIdentity<'_>,
    lock: bool,
    find: Find,
) -> Result<Vec<ResourceVersion>> {
    let table = identity.table;
    let withdrawn = find == Find::Withdrawn;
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
    } else if identity.medicine.is_some() && withdrawn {
        " and coalesce(received.data->>'name', upstream.name) = $4
          and (case when received.data->>'name' is not null then received.data->>'code' else upstream.code end)
              is not distinct from $5"
    } else if identity.medicine.is_some() {
        " and coalesce(received.data->>'name', f.name) = $4
          and (case when received.data->>'name' is not null then received.data->>'code' else f.code end)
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
    // A manual visit or health log edit keeps its own source. The nearest imported ancestor supplies the
    // upstream identity and received content, while the current row remains the correction target. The same holds
    // for a row that was corrected and then withdrawn.
    let upstream = if table == "encounter" || log.is_some() || withdrawn {
        let medicine = match table {
            "dose_event" => ", origin.medicine",
            "medication_statement" => ", origin.name, origin.code",
            _ => "",
        };
        // the one its source sent, as below
        let fhir = if table == "observation" {
            "coalesce(origin.source_fhir, origin.fhir) as fhir"
        } else {
            "l.fhir"
        };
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
            select l.id, l.src_id, {fhir}{medicine} from lineage l join src proof on proof.id = l.src_id
            join {table} origin on origin.id = l.id
            where proof.kind = 'fhir_import'
         ) upstream on true"
        )
    } else if table == "observation" {
        // an observation exports a resource built from the row; the one its source sent is kept as
        // `source_fhir` (rows stored before migration 1804 export what arrived)
        "cross join lateral (select f.id, f.src_id, coalesce(f.source_fhir, f.fhir) as fhir) upstream".to_string()
    } else {
        "cross join lateral (select f.id, f.src_id, f.fhir) upstream".to_string()
    };
    let labels = log.map_or_else(|| "f.sensitivity".into(), |spec| spec.sensitivity_sql("f"));
    let restricted = if table == crate::family::TABLE {
        "f.restricted"
    } else {
        "false"
    };
    let known = if withdrawn {
        // the app always stores a reason: a row without one does not say that a person withdrew it
        format!(
            "f.status = 'retracted' and coalesce(f.status_reason, '') <> '' and not {}",
            left_with_file("f.status_reason")
        )
    } else if find == Find::Any {
        "true".to_string()
    } else if log.is_some() {
        "f.status in ('current', 'provisional', 'retracted')".to_string()
    } else {
        "f.status in ('current', 'provisional')".to_string()
    };
    let replaced = if withdrawn {
        format!("exists (select 1 from {table} n where n.supersedes = f.id)")
    } else {
        "false".to_string()
    };
    let left_at = if find == Find::Any {
        format!(
            "case when f.status = 'retracted' and {} then coalesce(f.superseded_at, f.recorded_at) end",
            left_with_file("f.status_reason")
        )
    } else {
        "null::timestamptz".to_string()
    };
    // An accepted review item keeps the received version even if approval rewrote the FHIR.
    let sql = format!(
        "select f.id, coalesce(coalesce(nullif(received.data->'fhir', 'null'::jsonb), upstream.fhir) = $3
                  {same_medicine}, false) as same_json,
         f.status = 'retracted' as retracted, {replaced} as replaced,
         f.status in ('current', 'provisional') as on_file, {left_at} as left_at,
         {SOURCE_COLUMNS},
         {labels} as labels, {restricted} as restricted, {category} as category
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
            and s.import_ref like $2{shared_fence}
         order by f.recorded_at desc, f.id{row_lock}"
    );
    let mut query = sqlx::query_as::<_, ResourceVersion>(AssertSqlSafe(sql.as_str()))
        .bind(profile_id)
        .bind(reference_pattern(identity.tail))
        .bind(identity.resource);
    if let Some((name, code)) = identity.medicine {
        query = query.bind(name).bind(code);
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

pub enum Version {
    Unchanged,
    Changed(Uuid),
    /// The update of a version that its reviewer may not read, or whose file is closed to them. It replaces that
    /// version as [`Version::Changed`] does, and nothing of the answer may tell of it (issue 644).
    Hidden(Uuid),
    New(Kept),
}

/// What a new record takes over from the stored versions of its resource, which it does not replace.
#[derive(Debug, Default)]
pub struct Kept {
    pub labels: Vec<String>,
    /// A relative under the generic restriction ([`crate::family::RESTRICTED`]).
    pub restricted: bool,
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
    let mut versions = resource_versions(&mut *conn, profile_id, &incoming, &identity, false).await?;
    versions.retain(|version| version.same_issuer);
    let mut withdrawn = withdrawn_versions(conn, profile_id, &incoming, &identity, false).await?;
    withdrawn.retain(|version| !version.other_issuer);
    versions.extend(withdrawn);
    Ok(versions.into_iter().map(|version| version.id).collect())
}

/// A stored version that an accept can belong to.
struct Candidate {
    version: ResourceVersion,
    /// It carries a sensitive label, or the generic restriction.
    labelled: bool,
    /// The reviewer may not read it, or not open its file.
    hidden: bool,
    /// It counts, and nothing replaces it: it has a label and is of a category that the reviewer may not read at all,
    /// or it was withdrawn, has no label, and its file is closed to them.
    stays: bool,
}

/// The stored versions that an update can belong to, out of `candidates` in the order they are listed: for a result the
/// ones with its very reference, if there are any. One that a person withdrew counts only when none on file comes before
/// it. Doses are listed newest first, and of the other kinds the ones on file come first.
fn matching<'a>(candidates: impl Iterator<Item = &'a Candidate>, reference: Option<&str>) -> Vec<&'a Candidate> {
    let mut on_file = false;
    let (exact, reexports): (Vec<&Candidate>, Vec<&Candidate>) = candidates
        .filter(|c| {
            on_file |= c.version.on_file;
            c.version.on_file || !on_file
        })
        .partition(|c| reference == Some(c.version.source.import_ref.as_str()));
    if exact.is_empty() { reexports } else { exact }
}

/// The sensitive labels of the stored versions of this resource, whatever became of them. An update that replaces no
/// version takes them over, so that it does not show what a person closed. Of a version and its corrections the last
/// one decides, so a label that a person took off stays off. When the resource was stored more than once, nothing says
/// which of the records the update belongs to, and the labels of all of them count. A version known to come from
/// another issuer does not count.
async fn kept_from_versions(
    conn: &mut PgConnection,
    profile_id: Uuid,
    incoming: &ImportSource,
    identity: &ResourceIdentity<'_>,
) -> Result<Kept> {
    let mut versions = stored_versions(&mut *conn, profile_id, incoming, identity, false, Find::Any).await?;
    versions.retain(|version| !version.other_issuer);
    let versions: Vec<Uuid> = versions.into_iter().map(|version| version.id).collect();
    // a correction by hand has a source of its own, so it is not among the versions found. `offset 0` keeps each step
    // a lookup in the index on `supersedes`
    let table = identity.table;
    let labels = crate::health_log::kind_for_table(table)
        .map_or_else(|| "f.sensitivity".into(), |spec| spec.sensitivity_sql("f"));
    let restricted = if table == crate::family::TABLE {
        "f.restricted"
    } else {
        "false"
    };
    let sql = format!(
        "with recursive version as (
            select stored.id as root, stored.id, 0 as pos from unnest($1::uuid[]) as stored(id)
            union all
            select v.root, n.id, v.pos + 1 from version v
            cross join lateral (select id from {table} where supersedes = v.id offset 0) n
         )
         select distinct on (v.root) {labels}, {restricted} from {table} f join version v on v.id = f.id
         order by v.root, v.pos desc"
    );
    let last: Vec<(Vec<String>, bool)> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(versions)
        .fetch_all(conn)
        .await?;
    let mut kept = Kept::default();
    for (labels, restricted) in last {
        kept.labels = labels_added(kept.labels, &labels);
        kept.restricted |= restricted;
    }
    Ok(kept)
}

/// The stored version that the accept of `item` replaces, resolved only at review time. A version that the reviewer
/// may not read, or whose file is closed to them, counts too, but the answer never tells of it (issue 644): whether the
/// update is on file already is decided by the versions they see. An update that replaces a labelled version keeps its
/// label. The versions meant here are the ones that [`resource_versions`] and [`withdrawn_versions`] find.
///
/// When it is unclear which of several versions the update belongs to, it is stored beside them with the labels of all.
/// That is so for results without the very reference of the update. For two results with that reference, and for the
/// other kinds, it is so when one of them is labelled. Otherwise the newest one is replaced.
///
/// What a reviewer may read changes this in three cases:
/// - An exact copy of a version on file stores nothing when they see that version, and for a result when no other one
///   that they see has the very reference of the update. When they do not see the one that it would replace, it is
///   stored beside it with its labels: a person may have changed what came with that one.
/// - A version without a label that was withdrawn, and whose file is closed to them, is never replaced. An older one
///   can be replaced instead, where a reviewer who may open the file replaces the newest.
/// - A version of a category that they may not read at all is never replaced. It counts only when it has a label.
///   An update that belongs to it is stored beside it with that label. A reviewer who may read the category can replace
///   it.
///
/// The caller holds the profile version lock so concurrent decisions also see newly added facts.
pub async fn reviewed_version(
    conn: &mut PgConnection,
    item: &ReviewItem,
    user_id: Uuid,
    identity: &ResourceIdentity<'_>,
    edited: bool,
) -> Result<Version> {
    let (Some(household_id), Some(profile_id)) = (item.household_id, item.profile_id) else {
        return Ok(Version::New(Kept::default()));
    };
    let observation_reference = item.payload["src"]["import_ref"]
        .as_str()
        .filter(|_| identity.table == "observation");
    let Some(incoming) = reviewed_source(&mut *conn, item, identity).await? else {
        return Ok(Version::New(Kept::default()));
    };
    let permission = lock_own_permission(conn, &Principal::session(user_id, household_id), profile_id).await?;
    let on_file = resource_versions(conn, profile_id, &incoming, identity, true).await?;
    let withdrawn = withdrawn_versions(conn, profile_id, &incoming, identity, true).await?;
    let on_file = on_file.into_iter().map(|version| (version, true));
    let withdrawn = withdrawn.into_iter().filter(|version| !version.replaced);
    let mut candidates = Vec::new();
    for (version, live) in on_file.chain(withdrawn.map(|version| (version, false))) {
        // a withdrawn one also when nothing says who issued it, as an import asks
        if !version.same_issuer && (live || version.other_issuer) {
            continue;
        }
        let scope = version
            .category
            .as_deref()
            .map_or("read:records", crate::observations::category_scope);
        let labelled = !version.labels.is_empty() || version.restricted;
        let closed_category = !permission.has(scope);
        if closed_category && !labelled {
            continue;
        }
        let mut hidden = labelled && !permission.may_read_sensitive(scope);
        let mut stays = closed_category;
        if !hidden
            && let Some(source) = version.source.document_id
            && !crate::documents::earlier_file_allows(conn, &permission, source, !live).await?
        {
            hidden = true;
            stays = !live && !labelled;
        }
        candidates.push(Candidate {
            version,
            labelled,
            hidden,
            stays,
        });
    }
    // A withdrawn entry holds no copy of what the person approves now. It is answered as the earlier version,
    // so the entry that comes back keeps its labels. An answer that nothing was stored would tell of a hidden copy.
    let seen = matching(candidates.iter().filter(|c| !c.hidden), observation_reference);
    let copy_of = |c: &&Candidate| !edited && c.version.same_json && !c.version.retracted;
    if seen.iter().any(copy_of) {
        return Ok(Version::Unchanged);
    }
    // Before the choice, so that an upgrade that committed before this refuses an update and a new record alike. The
    // accept asks again after its last write.
    crate::migrate::refuse_newer_schema(&mut *conn).await?;
    let matches = matching(candidates.iter(), observation_reference);
    let reexport = observation_reference.is_some_and(|r| matches.iter().all(|c| c.version.source.import_ref != r));
    let several = matches.len() > 1 && (reexport || matches.iter().any(|c| c.labelled));
    if !several
        && let Some(old) = matches.iter().find(|c| !c.stays)
        && !(old.hidden && matches.iter().any(copy_of))
    {
        let id = old.version.id;
        return Ok(if old.hidden {
            Version::Hidden(id)
        } else {
            Version::Changed(id)
        });
    }
    Ok(Version::New(
        kept_from_versions(conn, profile_id, &incoming, identity).await?,
    ))
}
