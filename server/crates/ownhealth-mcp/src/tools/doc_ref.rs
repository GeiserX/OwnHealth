//! One document reference for every tool that takes one (get_document_page, propose, a medication
//! label and family evidence in propose_change). Each accepts every form another answer hands out: the
//! catalogue's `doc_<day|undated|redacted>_<8 hex>`, a record's `record_document_<digest>` (minimal and
//! pseudonymous modes), and (full identity mode only) a document id. Minimal mode ignores a handle's
//! day. A reference names a document only when exactly one active document matches; the caller then
//! applies its own visibility rules.

use std::sync::LazyLock;

use chrono::NaiveDate;
use ownhealth_core::access::Principal;
use regex::Regex;
use sqlx::PgConnection;
use uuid::Uuid;

#[allow(clippy::unwrap_used)] // a source literal
static CATALOGUE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^doc_(\d{4}-\d{2}-\d{2}|undated|redacted)_([0-9a-f]{8})$").unwrap());

enum Wanted<'a> {
    Id(Uuid),
    /// The day is the handle's collection day; `undated` and `redacted` (minimal mode) match any day.
    Catalogue {
        day: Option<NaiveDate>,
        hex: &'a str,
    },
    Record(&'a str),
}

fn parse(raw: &str) -> Option<Wanted<'_>> {
    if let Ok(id) = Uuid::parse_str(raw) {
        return Some(Wanted::Id(id));
    }
    if let Some(m) = CATALOGUE_RE.captures(raw) {
        let day = m.get(1)?.as_str();
        let day = if day == "undated" || day == "redacted" {
            None
        } else {
            Some(NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?)
        };
        return Some(Wanted::Catalogue {
            day,
            hex: m.get(2)?.as_str(),
        });
    }
    raw.starts_with("record_document_").then_some(Wanted::Record(raw))
}

/// Whether the text has the shape of a document reference at all.
pub(crate) fn is_reference(raw: &str) -> bool {
    parse(raw).is_some()
}

/// Where a reference may point.
#[derive(Clone, Copy)]
pub(crate) enum Within {
    Profile(Uuid),
    /// Every profile of the household; the caller checks the token reaches the one it finds.
    Household(Uuid),
}

/// The active documents a reference matches, oldest first, before visibility.
pub(crate) async fn candidates(
    conn: &mut PgConnection,
    secret: &str,
    principal: &Principal,
    raw: &str,
    within: Within,
) -> ownhealth_core::Result<Vec<Uuid>> {
    let Some(wanted) = parse(raw) else {
        return Ok(Vec::new());
    };
    // a document id names a document only in full identity mode: the other modes never hand one out,
    // so a guessed id must not tell an existing document from a missing one
    if matches!(wanted, Wanted::Id(_)) && principal.identity_mode != "full" {
        return Ok(Vec::new());
    }
    // minimal mode never shows a collection day (`doc_redacted_<hex>`), so it reads a dated handle as
    // the redacted one: a guessed day must not ground where a wrong one does not, and a handle another
    // mode showed still opens
    let wanted = match wanted {
        Wanted::Catalogue { hex, .. } if principal.identity_mode == "minimal" => Wanted::Catalogue { day: None, hex },
        other => other,
    };
    let (profile, household) = match within {
        Within::Profile(p) => (Some(p), None),
        Within::Household(h) => (None, Some(h)),
    };
    let scope = "d.status = 'active' and ($1::uuid is null or d.profile_id = $1) \
                 and ($2::uuid is null or d.profile_id in (select id from profile where household_id = $2))";
    Ok(match wanted {
        Wanted::Id(id) => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "select d.id from document d where {scope} and d.id = $3"
            )))
            .bind(profile)
            .bind(household)
            .bind(id)
            .fetch_all(&mut *conn)
            .await?
        }
        Wanted::Catalogue { day, hex } => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "select d.id from document d where {scope} and replace(d.id::text, '-', '') like $3 \
                 and ($4::date is null or (d.collected_at at time zone 'UTC')::date = $4) \
                 order by d.created_at, d.id"
            )))
            .bind(profile)
            .bind(household)
            .bind(format!("{hex}%"))
            .bind(day)
            .fetch_all(&mut *conn)
            .await?
        }
        Wanted::Record(handle) => {
            let ids: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "select d.id from document d where {scope} order by d.created_at, d.id"
            )))
            .bind(profile)
            .bind(household)
            .fetch_all(&mut *conn)
            .await?;
            ids.into_iter()
                .filter(|id| crate::v2_contract::record_handle(secret, principal, "document", *id) == handle)
                .collect()
        }
    })
}
