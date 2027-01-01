//! The lane services the tools call (state, genome, normalizer, PDF word layer), behind one trait
//! so tests can put careless stand-ins in their place (the Python tests monkeypatched the same
//! functions). `Lanes` is what ships: it calls lanes A, B, D and E.

use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use futures::future::BoxFuture;
use ownhealth_core::acceptance::Check;
use ownhealth_core::access::{Permission, Scopes};
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::issuer::GroupsShown;
use ownhealth_core::{Error, Result};
use ownhealth_normalize::{Normalized, ResolveQuery, RowIn};
use ownhealth_rules::{DaysLeftOut, DrugDay};
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

/// The arguments of `get_genome_findings` lane D sees.
#[derive(Debug, Clone, Default)]
pub struct FindingsArgs {
    pub category: Option<String>,
    pub gene: Option<String>,
    pub min_evidence: String,
    pub as_of: NaiveDate,
    /// The answer's exact cutoff: a dataset imported later the same day is not yet on file.
    pub known_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Answer as if a finding the gate hides were not on file (`FindingsQuery::hidden_as_absent`).
    pub hidden_as_absent: bool,
}

#[derive(Debug, Clone, Default)]
pub struct VariantArgs {
    pub rsid: Option<String>,
    pub hgvs: Option<String>,
    pub region: Option<String>,
    pub cursor: Option<String>,
}

/// A lookup lane D cannot answer, with a stable code (`GenomeQueryError`: rsid_unknown,
/// hgvs_unresolved, region_too_large, bad_input, no_genome).
#[derive(Debug)]
pub enum LookupError {
    Query {
        code: String,
        message: String,
        fix: Option<String>,
    },
    Other(Error),
}

impl From<Error> for LookupError {
    fn from(e: Error) -> Self {
        LookupError::Other(e)
    }
}

/// One row of `propose` for the normalizer.
#[derive(Debug, Clone)]
pub struct ProposedRow {
    pub profile_id: Uuid,
    pub printed_name: String,
    pub printed_value: String,
    pub printed_unit: Option<String>,
    pub printed_range: Option<String>,
    /// The lab's printed flag beside the value (`H`, `L`, `*`), when the row has one.
    pub printed_flag: Option<String>,
    pub effective_at: DateTime<FixedOffset>,
    pub lang: String,
    /// The lab of the report the row is grounded in: an unmapped name resolves with it, as the PDF
    /// import, corrections and rederive resolve it (issue 313).
    pub provider: Option<String>,
    /// The agent's access: the row's checks compare it only with the results this may read.
    pub reader: Permission,
}

pub trait Services: Send + Sync {
    /// `state.rules_version()`.
    fn rules_version(&self) -> Result<String>;
    /// `{version, sha256, files}` of the rule pack in force (the rules resource).
    fn rule_pack(&self) -> Result<Value>;
    /// The state body as if the profile never had the wearable days in `left_out`
    /// (`tools::wearables::days_left_out`). It writes nothing.
    fn build_state<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        profile_id: Uuid,
        as_of: NaiveDate,
        left_out: &'a DaysLeftOut,
    ) -> BoxFuture<'a, Result<Value>>;
    /// When the state stored for the day of `body` was stored (`ownhealth_rules::stored_at`).
    fn state_stored_at<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        profile_id: Uuid,
        body: &'a Value,
    ) -> BoxFuture<'a, Result<Option<DateTime<Utc>>>>;
    /// Store a state body built with nothing left out, unless another was stored after `stored_at`.
    fn store_state<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        profile_id: Uuid,
        body: &'a Value,
        stored_at: Option<DateTime<Utc>>,
    ) -> BoxFuture<'a, Result<()>>;
    /// The state body rendered for an agent: every section stays (the tool trims by scope), and the
    /// groups the body names show as `groups` says ([`ownhealth_rules::groups_of`]).
    fn render(&self, body: &Value, lang: &str, units: &str, identity_mode: &str, groups: &GroupsShown)
    -> Result<Value>;
    fn check_drug<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        profile_id: Uuid,
        drug: &'a str,
        scopes: &'a Scopes,
        lang: &'a str,
        on: DrugDay<'a>,
    ) -> BoxFuture<'a, Result<Value>>;
    fn resolve_drug<'a>(&'a self, conn: &'a mut PgConnection, name: &'a str) -> BoxFuture<'a, Result<Option<Value>>>;
    /// The `Findings` of lane D as JSON: findings (each with `clinvar_now` once a ClinVar release was
    /// compared), not_assessed, withheld_sensitive, withheld_minor, db_versions, assay.
    fn list_findings<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        profile_id: Uuid,
        gate: &'a ownhealth_genome::Gate,
        q: &'a FindingsArgs,
    ) -> BoxFuture<'a, Result<Value>>;
    fn lookup_variant<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        blobs: &'a BlobStore,
        profile_id: Uuid,
        gate: &'a ownhealth_genome::Gate,
        q: &'a VariantArgs,
    ) -> BoxFuture<'a, Result<Value, LookupError>>;
    /// The alias group a name resolves to, None when it does not (or the normalizer refused it).
    fn resolve_analyte<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        name: &'a str,
        lang: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>>>;
    /// The normalized row, and the checks for the accepted results it matches, for the reviewer
    /// ([`ownhealth_normalize::normalize_proposed_row`]).
    fn normalize_row<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        row: &'a ProposedRow,
    ) -> BoxFuture<'a, Result<(Normalized, Vec<Check>)>>;
    #[allow(clippy::too_many_arguments)]
    fn ground_value<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        blobs: &'a BlobStore,
        document_id: Uuid,
        page_no: i32,
        name: &'a str,
        value: &'a str,
        unit: Option<&'a str>,
        near: Option<[f64; 4]>,
    ) -> BoxFuture<'a, Result<Option<crate::grounding::Located>>>;
    /// The words of one page, in reading order.
    fn page_words<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        blobs: &'a BlobStore,
        document_id: Uuid,
        page_no: i32,
    ) -> BoxFuture<'a, Result<Vec<String>>>;
    /// Whether the page has a word layer a printed value can be confirmed on: at least one
    /// stored word that may ground a value. Hidden words, and the words of a native layer that
    /// was not proven visible, do not count.
    fn has_word_layer<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        blobs: &'a BlobStore,
        document_id: Uuid,
        page_no: i32,
    ) -> BoxFuture<'a, Result<bool>>;
}

/// The services as they ship.
#[derive(Debug, Clone, Copy, Default)]
pub struct Lanes;

impl Services for Lanes {
    fn rules_version(&self) -> Result<String> {
        ownhealth_rules::rules_version()
    }

    fn rule_pack(&self) -> Result<Value> {
        let pack = ownhealth_rules::load_pack().map_err(|e| Error::Other(anyhow::anyhow!("rule pack: {e}")))?;
        Ok(serde_json::json!({"version": pack.version, "sha256": pack.sha256, "files": pack.files}))
    }

    fn build_state<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        profile_id: Uuid,
        as_of: NaiveDate,
        left_out: &'a DaysLeftOut,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(ownhealth_rules::state_without(conn, profile_id, as_of, left_out))
    }

    fn state_stored_at<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        profile_id: Uuid,
        body: &'a Value,
    ) -> BoxFuture<'a, Result<Option<DateTime<Utc>>>> {
        Box::pin(ownhealth_rules::stored_at(conn, profile_id, body))
    }

    fn store_state<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        profile_id: Uuid,
        body: &'a Value,
        stored_at: Option<DateTime<Utc>>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(ownhealth_rules::store_state(conn, profile_id, body, stored_at))
    }

    fn render(
        &self,
        body: &Value,
        lang: &str,
        units: &str,
        identity_mode: &str,
        groups: &GroupsShown,
    ) -> Result<Value> {
        ownhealth_rules::render_shown(body, lang, units, identity_mode, None, groups)
    }

    fn check_drug<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        profile_id: Uuid,
        drug: &'a str,
        scopes: &'a Scopes,
        lang: &'a str,
        on: DrugDay<'a>,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(ownhealth_rules::drugs::check_drug(
            conn, profile_id, drug, scopes, lang, on,
        ))
    }

    fn resolve_drug<'a>(&'a self, conn: &'a mut PgConnection, name: &'a str) -> BoxFuture<'a, Result<Option<Value>>> {
        Box::pin(ownhealth_rules::resolve_drug(conn, name))
    }

    fn list_findings<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        profile_id: Uuid,
        gate: &'a ownhealth_genome::Gate,
        q: &'a FindingsArgs,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            let lane_q = ownhealth_genome::FindingsQuery {
                category: q.category.as_deref(),
                gene: q.gene.as_deref(),
                min_evidence: Some(q.min_evidence.as_str()),
                as_of: Some(q.as_of),
                known_at: q.known_at,
                hidden_as_absent: q.hidden_as_absent,
                for_backup: false,
            };
            let mut found = ownhealth_genome::list_findings(&mut *conn, profile_id, gate, &lane_q).await?;
            ownhealth_genome::clinvar::attach_now(conn, profile_id, q.as_of, gate, &mut found).await?;
            Ok(found)
        })
    }

    fn lookup_variant<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        blobs: &'a BlobStore,
        profile_id: Uuid,
        gate: &'a ownhealth_genome::Gate,
        q: &'a VariantArgs,
    ) -> BoxFuture<'a, Result<Value, LookupError>> {
        Box::pin(async move {
            let lane_q = ownhealth_genome::VariantQuery {
                rsid: q.rsid.as_deref(),
                hgvs: q.hgvs.as_deref(),
                region: q.region.as_deref(),
                cursor: q.cursor.as_deref(),
            };
            match ownhealth_genome::lookup_variant(conn, blobs, profile_id, gate, &lane_q).await {
                Ok(Ok(v)) => Ok(v),
                Ok(Err(e)) => Err(LookupError::Query {
                    code: e.code.to_string(),
                    message: e.message,
                    fix: e.fix,
                }),
                Err(e) => Err(LookupError::Other(e)),
            }
        })
    }

    fn resolve_analyte<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        name: &'a str,
        lang: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>>> {
        Box::pin(async move {
            let q = ResolveQuery {
                lang,
                ..Default::default()
            };
            match ownhealth_normalize::resolve_analyte(Some(conn), name, &q).await {
                // An unmapped name still gets a storage slug. It is not a vocabulary match:
                // search the printed names so a panel can offer each matching analyte.
                Ok(r) if r.refused || r.candidates.is_empty() || r.alias_group.is_empty() => Ok(None),
                Ok(r) => Ok(Some(r.alias_group)),
                Err(Error::NotFound(_)) => Ok(None),
                Err(e) => Err(e),
            }
        })
    }

    fn normalize_row<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        row: &'a ProposedRow,
    ) -> BoxFuture<'a, Result<(Normalized, Vec<Check>)>> {
        Box::pin(async move {
            let r = RowIn {
                profile_id: row.profile_id,
                printed_name: &row.printed_name,
                printed_value: &row.printed_value,
                printed_unit: row.printed_unit.as_deref(),
                printed_range: row.printed_range.as_deref(),
                printed_flag: row.printed_flag.as_deref(),
                // a proposed row states its collection date only (`start_of_day` of the day the agent read)
                timing: ownhealth_core::observations::EffectiveTiming::new(
                    row.effective_at,
                    ownhealth_core::observations::EffectivePrecision::Date,
                ),
                lang: &row.lang,
                specimen: None,
                provider: row.provider.as_deref(),
                loinc: None,
                method: None,
                document_id: None,
            };
            ownhealth_normalize::normalize_proposed_row(conn, &r, &row.reader).await
        })
    }

    fn ground_value<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        blobs: &'a BlobStore,
        document_id: Uuid,
        page_no: i32,
        name: &'a str,
        value: &'a str,
        unit: Option<&'a str>,
        near: Option<[f64; 4]>,
    ) -> BoxFuture<'a, Result<Option<crate::grounding::Located>>> {
        Box::pin(async move {
            let words = ownhealth_ingest_pdf::grounding_words(conn, blobs, document_id, page_no).await?;
            Ok(crate::grounding::locate_row(&words, name, value, unit, near))
        })
    }

    fn page_words<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        blobs: &'a BlobStore,
        document_id: Uuid,
        page_no: i32,
    ) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            let words = ownhealth_ingest_pdf::page_words(conn, blobs, document_id, page_no).await?;
            Ok(words.into_iter().map(|w| w.text).collect())
        })
    }

    fn has_word_layer<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        blobs: &'a BlobStore,
        document_id: Uuid,
        page_no: i32,
    ) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            // the same words `ground_value` reads: what cannot ground a value is no word layer
            let words = ownhealth_ingest_pdf::grounding_words(conn, blobs, document_id, page_no).await?;
            Ok(words.iter().any(|w| w.hidden.is_none()))
        })
    }
}
