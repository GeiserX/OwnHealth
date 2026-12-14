//! One document reference for every tool that takes one (get_document_page, propose, a medication
//! label and family evidence in propose_change). Each accepts every form another answer hands out: the
//! catalogue's `doc_<day|undated|redacted>_<8 hex>`, a record's `record_document_<digest>` (minimal and
//! pseudonymous modes), and (full identity mode only) a document id. Minimal mode ignores a handle's
//! day. A reference names a document only when exactly one active document matches; the caller then
//! applies its own visibility rules.

use chrono::NaiveDate;
use ownhealth_core::access::{Permission, Principal};
use sqlx::PgConnection;
use uuid::Uuid;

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
    if let Some((day, hex)) = catalogue(raw) {
        return Some(Wanted::Catalogue { day, hex });
    }
    raw.starts_with("record_document_").then_some(Wanted::Record(raw))
}

/// `doc_<YYYY-MM-DD|undated|redacted>_<8 lowercase hex>`: the handle's day (none for `undated` and
/// `redacted`) and its hex.
fn catalogue(raw: &str) -> Option<(Option<NaiveDate>, &str)> {
    let (day, hex) = raw.strip_prefix("doc_")?.rsplit_once('_')?;
    if hex.len() != 8 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let day = match day {
        "undated" | "redacted" => None,
        // exactly YYYY-MM-DD: chrono alone would also read unpadded fields such as 2026-3-1
        _ if day.len() == 10
            && day.bytes().enumerate().all(|(i, b)| match i {
                4 | 7 => b == b'-',
                _ => b.is_ascii_digit(),
            }) =>
        {
            Some(NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?)
        }
        _ => return None,
    };
    Some((day, hex))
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

/// The one document of the profile a reference names among those the caller may open, or none when
/// no visible document or more than one matches. A match the caller cannot open neither names a
/// document nor makes a visible one ambiguous, so an answer never tells a hidden document apart.
pub(crate) async fn one_visible(
    conn: &mut PgConnection,
    secret: &str,
    principal: &Principal,
    perm: &Permission,
    raw: &str,
) -> ownhealth_core::Result<Option<Uuid>> {
    let mut found = None;
    for id in candidates(&mut *conn, secret, principal, raw, Within::Profile(perm.profile.id)).await? {
        if super::records::document_visible(&mut *conn, perm, id).await? && found.replace(id).is_some() {
            return Ok(None);
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::catalogue;

    #[test]
    fn catalogue_handles_keep_their_exact_form() {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 3, 1);
        assert_eq!(catalogue("doc_2026-03-01_0a1b2c3d"), Some((day, "0a1b2c3d")));
        assert_eq!(catalogue("doc_undated_0a1b2c3d"), Some((None, "0a1b2c3d")));
        assert_eq!(catalogue("doc_redacted_ffffffff"), Some((None, "ffffffff")));
        for bad in [
            "doc_2026-3-01_0a1b2c3d",
            "doc_2026-03-1_0a1b2c3d",
            "doc_2026-02-30_0a1b2c3d",
            "doc_2026/03/01_0a1b2c3d",
            "doc_+026-03-01_0a1b2c3d",
            "doc_undated_0A1B2C3D",
            "doc_undated_0a1b2c3",
            "doc_undated_0a1b2c3d4",
            "doc_undated_0a1b2c3g",
            "doc_someday_0a1b2c3d",
            "doc__0a1b2c3d",
            "doc_undated",
            "xdoc_undated_0a1b2c3d",
            "doc_undated_0a1b2c3d ",
        ] {
            assert_eq!(catalogue(bad), None, "{bad}");
        }
    }
}
