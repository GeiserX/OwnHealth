//! The issuer of a document: the lab or provider that wrote it.
//!
//! The issuer belongs to the document, so a reader sees it only with the scope the document itself
//! needs ([`scope_for`]), whatever the scope of a fact that cites the document. A vital sign read
//! from a lab report reaches a `read:vitals` reader; the report's lab does not.
//!
//! Every surface that shows an issuer goes through this module:
//! - the provider name of a document ([`DocIssuer::shown`]);
//! - the issuer part of a document-region label, `"LabNorte · 2026-09-14 · p2"`
//!   ([`DocIssuer::label`], [`label_without_issuer`]);
//! - the lab part of an unmapped alias group, `name@labnorte` ([`DocIssuer::group`],
//!   [`groups_shown`]).
//!
//! A shown issuer is a read through the document's scope, so a [`Permission`] records it
//! (`record_read`) when that scope came from emergency access.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};

use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::access::{Permission, Scopes};
use crate::documents::{CGM_SQL, scope_for};
use crate::error::Result;

/// What a region label says in place of an issuer: the label of a report that names none.
pub const NO_ISSUER: &str = "Lab report";

/// What the lab part of an unmapped alias group says when it is hidden: the slug a lab with no
/// usable name gets (`normalize::resolve::unmapped_group`).
pub const NO_ISSUER_SLUG: &str = "provider";

/// Who reads: whether they may see what a scope opens. A [`Permission`] records the read, so an
/// issuer shown through emergency access counts as a use of it.
pub trait Reader {
    fn shows(&self, scope: &str) -> bool;
}

impl Reader for Permission {
    fn shows(&self, scope: &str) -> bool {
        let ok = self.has(scope);
        if ok {
            self.record_read(&[scope]);
        }
        ok
    }
}

impl Reader for Scopes {
    fn shows(&self, scope: &str) -> bool {
        self.contains(scope)
    }
}

/// The issuer of one document and the scope the document needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocIssuer {
    provider: Option<String>,
    scope: &'static str,
}

impl DocIssuer {
    pub fn new(provider: Option<String>, doc_type: Option<&str>, cgm: bool) -> Self {
        DocIssuer {
            provider: provider.filter(|p| !p.trim().is_empty()),
            scope: scope_for(doc_type, cgm),
        }
    }

    /// The scope the document needs, and so its issuer.
    pub fn scope(&self) -> &'static str {
        self.scope
    }

    /// The issuer for a comparison that never leaves the server (a change of lab on a trend).
    pub fn raw(&self) -> Option<&str> {
        self.provider.as_deref()
    }

    /// The issuer as `reader` may see it: None when the document names none or the reader lacks
    /// the document's scope.
    pub fn shown(&self, reader: &impl Reader) -> Option<&str> {
        let provider = self.provider.as_deref()?;
        reader.shows(self.scope).then_some(provider)
    }

    /// A document-region label of this document as `reader` may see it. The label was written when
    /// the value was read, so it is judged by its own text, not by today's provider name.
    pub fn label<'a>(&self, reader: &impl Reader, label: &'a str) -> Cow<'a, str> {
        let neutral = label_without_issuer(label);
        if neutral == label || reader.shows(self.scope) {
            Cow::Borrowed(label)
        } else {
            Cow::Owned(neutral)
        }
    }

    /// An alias group of a row read from this document as `reader` may see it.
    pub fn group<'a>(&self, reader: &impl Reader, group: &'a str) -> Cow<'a, str> {
        if !group.contains('@') || reader.shows(self.scope) {
            Cow::Borrowed(group)
        } else {
            Cow::Owned(group_without_issuer(group))
        }
    }
}

/// The issuers of documents `ids`. Unknown ids are left out.
pub async fn document_issuers(conn: &mut PgConnection, ids: &[Uuid]) -> Result<HashMap<Uuid, DocIssuer>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(Uuid, Option<String>, Option<String>, bool)> = sqlx::query_as(AssertSqlSafe(format!(
        "select d.id, d.provider_name, d.doc_type, {CGM_SQL} from document d where d.id = any($1)"
    )))
    .bind(ids)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, provider, doc_type, cgm)| (id, DocIssuer::new(provider, doc_type.as_deref(), cgm)))
        .collect())
}

fn is_page(part: &str) -> bool {
    part.strip_prefix('p')
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn is_date(part: &str) -> bool {
    chrono::NaiveDate::parse_from_str(part, "%Y-%m-%d").is_ok()
}

/// A document-region label ([`crate::provenance::region_label`], `"LabNorte · 2026-09-14 · p2"`)
/// with its issuer replaced by [`NO_ISSUER`]: `"Lab report · 2026-09-14 · p2"`. Only the date and
/// page at the label's end are kept, so an issuer that holds the separator itself never shows.
pub fn label_without_issuer(label: &str) -> String {
    let mut parts = label.rsplit(" · ");
    let mut tail = Vec::new();
    if let Some(page) = parts.next().filter(|p| is_page(p)) {
        tail.push(page);
        if let Some(day) = parts.next().filter(|d| is_date(d)) {
            tail.push(day);
        }
    }
    tail.push(NO_ISSUER);
    tail.reverse();
    tail.join(" · ")
}

/// An alias group with its lab part hidden: `name@labnorte` -> `name@provider`. A group without a
/// lab part is returned as is.
pub fn group_without_issuer(group: &str) -> String {
    match group.split_once('@') {
        Some((name, _)) => format!("{name}@{NO_ISSUER_SLUG}"),
        None => group.to_string(),
    }
}

/// Alias groups of profile `profile_id` as `reader` may see them, for an answer that names groups
/// rather than rows (how a query resolved). The lab part of a group shows only when the reader
/// may see the issuer of every document a row of the group was read from.
pub async fn groups_shown(
    conn: &mut PgConnection,
    reader: &impl Reader,
    profile_id: Uuid,
    groups: &[String],
) -> Result<BTreeMap<String, String>> {
    let mut out: BTreeMap<String, String> = groups.iter().map(|g| (g.clone(), g.clone())).collect();
    let with_lab: Vec<&String> = groups.iter().filter(|g| g.contains('@')).collect();
    if with_lab.is_empty() {
        return Ok(out);
    }
    let rows: Vec<(String, Option<String>, bool)> = sqlx::query_as(AssertSqlSafe(format!(
        "select distinct o.alias_group, d.doc_type, {CGM_SQL} from observation o \
         join document d on d.id = o.document_id where o.profile_id = $1 and o.alias_group = any($2)"
    )))
    .bind(profile_id)
    .bind(&with_lab)
    .fetch_all(conn)
    .await?;
    for (group, doc_type, cgm) in rows {
        if !reader.shows(scope_for(doc_type.as_deref(), cgm)) {
            out.insert(group.clone(), group_without_issuer(&group));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_label_without_its_issuer_keeps_the_date_and_page() {
        assert_eq!(
            label_without_issuer("LabNorte · 2026-09-14 · p2"),
            "Lab report · 2026-09-14 · p2"
        );
        assert_eq!(label_without_issuer("LabNorte · p3"), "Lab report · p3");
        assert_eq!(
            label_without_issuer("Lab · Norte · 2026-09-14 · p2"),
            "Lab report · 2026-09-14 · p2"
        );
        assert_eq!(label_without_issuer("LabNorte"), "Lab report");
        assert_eq!(label_without_issuer("LabNorte · 2026-09-14"), "Lab report");
    }

    #[test]
    fn a_group_without_its_issuer_keeps_the_name() {
        assert_eq!(group_without_issuer("ferritina@labnorte"), "ferritina@provider");
        assert_eq!(group_without_issuer("ldl_c"), "ldl_c");
    }

    #[test]
    fn the_issuer_shows_only_with_the_documents_scope() {
        let lab = DocIssuer::new(Some("LabNorte".into()), Some("lab_report"), false);
        let vitals: Scopes = ["read:vitals".to_string()].into_iter().collect();
        let labs: Scopes = ["read:labs".to_string()].into_iter().collect();
        assert_eq!(lab.shown(&vitals), None);
        assert_eq!(lab.shown(&labs), Some("LabNorte"));
        assert_eq!(
            lab.label(&vitals, "LabNorte · 2026-09-14 · p1"),
            "Lab report · 2026-09-14 · p1"
        );
        assert_eq!(
            lab.label(&labs, "LabNorte · 2026-09-14 · p1"),
            "LabNorte · 2026-09-14 · p1"
        );
        assert_eq!(lab.group(&vitals, "pulso@labnorte"), "pulso@provider");
        assert_eq!(lab.group(&labs, "pulso@labnorte"), "pulso@labnorte");
    }
}
