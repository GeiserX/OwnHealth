//! The issuer of a document: the lab or provider that wrote it.
//!
//! The issuer belongs to the document, so a reader sees it only with the scope the document itself
//! needs ([`scope_for`]), whatever the scope of a fact that cites the document. A vital sign read
//! from a lab report reaches a `read:vitals` reader; the report's lab does not.
//!
//! Every surface that shows an issuer goes through this module:
//! - the provider name of a document ([`DocIssuer::shown`]);
//! - the issuer part of a source label ([`src_label_shown`], [`src_labels`]): a document region,
//!   `"LabNorte · 2026-09-14 · p2"`, or a FHIR import, `"Hospital Norte · Observation · 2026-09-14"`;
//! - the lab part of an unmapped alias group, `name@labnorte` ([`groups_shown`], [`GroupsShown`]),
//!   also when a reader names a group ([`groups_named`]). One rule decides it for a whole group, on
//!   a row and in a reply that names groups alike, so every name a reader is shown opens again;
//! - the vendor template that read a value, named after its lab ([`parser_shown`]).
//!
//! A label or group that names an issuer and has no document to judge it by is hidden unless the
//! reader may read lab reports: it fails closed.
//!
//! A reader whose identity mode is not `full` (a token in pseudonymous or minimal mode,
//! [`Reader::names_issuers`]) sees no issuer inside a string, whatever its scopes: every group reads
//! `name@provider` and so names every lab behind it, a lab name it types reads as a lab that does not
//! exist, and a label or template id shows no lab. A provider name under its own key
//! ([`DocIssuer::shown`]) still reaches the MCP identity boundary, which shows its role instead. `tests/issuer_surfaces.rs` lists every place that
//! emits a source label, a provider or an alias group, so a new one cannot skip this module.
//!
//! A shown issuer is a read through the document's scope, so a [`Permission`] records it
//! (`record_read`) when that scope came from emergency access. An issuer that stays hidden records
//! nothing.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Utc};

use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::access::{Permission, Scopes};
use crate::documents::{CGM_SQL, scope_for};
use crate::error::Result;

/// What a region label says in place of an issuer: the label of a report that names none.
pub const NO_ISSUER: &str = "Lab report";

/// What a FHIR import label says in place of the connection that sent it.
pub const NO_FHIR_ISSUER: &str = "FHIR import";

/// The scope that shows an issuer with no document to judge it by.
const NO_DOCUMENT_SCOPE: &str = "read:labs";

/// What the lab part of an unmapped alias group says when it is hidden: the slug a lab with no
/// usable name gets (`normalize::resolve::unmapped_group`).
pub const NO_ISSUER_SLUG: &str = "provider";

/// Who reads: whether they may see what a scope opens. Asking ([`Reader::may`]) records nothing; a
/// [`Permission`] records a read ([`Reader::record`]) only for what is shown, so an issuer shown
/// through emergency access counts as a use of it and one that stays hidden does not.
pub trait Reader {
    /// Whether the reader holds `scope`. Asking is not a read.
    fn may(&self, scope: &str) -> bool;

    /// Count a read through `scope`: something it opens was shown.
    fn record(&self, _scope: &str) {}

    /// Whether the reader is shown an issuer's name inside a group, a label or a template id. A
    /// reader whose identity mode hides providers is not, whatever its scopes.
    fn names_issuers(&self) -> bool {
        true
    }

    /// [`Reader::shows`] for an issuer written inside a string: false when the reader is shown no
    /// issuer names at all, and then nothing is recorded.
    fn shows_name(&self, scope: &str) -> bool {
        self.names_issuers() && self.shows(scope)
    }

    /// Whether the reader may see what `scope` opens, counting the read when they may.
    fn shows(&self, scope: &str) -> bool {
        let ok = self.may(scope);
        if ok {
            self.record(scope);
        }
        ok
    }
}

impl Reader for Permission {
    fn may(&self, scope: &str) -> bool {
        self.has(scope)
    }

    fn record(&self, scope: &str) {
        self.record_read(&[scope]);
    }

    fn names_issuers(&self) -> bool {
        !self.issuers_hidden
    }
}

impl Reader for Scopes {
    fn may(&self, scope: &str) -> bool {
        self.contains(scope)
    }
}

/// A reader asked without counting a read: for a check whose answer shows no issuer.
struct Quiet<'a, R: ?Sized>(&'a R);

impl<R: Reader + ?Sized> Reader for Quiet<'_, R> {
    fn may(&self, scope: &str) -> bool {
        self.0.may(scope)
    }

    fn names_issuers(&self) -> bool {
        self.0.names_issuers()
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

    /// A document-region label of this document as `reader` may see it ([`src_label_shown`]).
    pub fn label<'a>(&self, reader: &impl Reader, label: &'a str) -> Cow<'a, str> {
        src_label_shown(Some(self), reader, "document_region", label)
    }
}

/// Label `label` of a source of kind `kind`, read from the document `issuer` belongs to, as `reader`
/// may see it. The label was written when the source was made, so it is judged by its own text, not
/// by today's provider name. A kind whose label names no issuer is returned as is; with no document,
/// an issuer shows only to a reader of lab reports.
pub fn src_label_shown<'a>(
    issuer: Option<&DocIssuer>,
    reader: &impl Reader,
    kind: &str,
    label: &'a str,
) -> Cow<'a, str> {
    let neutral = match kind {
        "document_region" => label_without_issuer(label),
        "fhir_import" => fhir_label_without_issuer(label),
        _ => return Cow::Borrowed(label),
    };
    let scope = issuer.map_or(NO_DOCUMENT_SCOPE, DocIssuer::scope);
    if neutral == label || reader.shows_name(scope) {
        Cow::Borrowed(label)
    } else {
        Cow::Owned(neutral)
    }
}

/// Alias groups as one reader may see them, decided by [`groups_shown`]: the one rule for the lab
/// part of a group, wherever the group is shown. A row shows its group through
/// [`GroupsShown::group_shown`], so the name on a row is the name that reopens it ([`groups_named`]).
/// A group the map was not built for fails closed: its lab part is hidden.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupsShown(BTreeMap<String, String>);

impl GroupsShown {
    /// Alias group `group` as the reader may see it.
    pub fn group_shown<'a>(&'a self, group: &'a str) -> Cow<'a, str> {
        match self.0.get(group) {
            Some(shown) => Cow::Borrowed(shown.as_str()),
            None if names_issuer(group) => Cow::Owned(group_without_issuer(group)),
            None => Cow::Borrowed(group),
        }
    }
}

/// Whether text a reader typed is an alias group with a lab part (`pulso@labnorte`,
/// `pulso@provider`), which [`groups_named`] answers, rather than a printed name that holds an `@`
/// (`Pulse @ rest`), which is looked up by name. A group never holds a space: the normalizer writes
/// one from slugs.
pub fn is_group_name(text: &str) -> bool {
    text.contains('@') && !text.chars().any(char::is_whitespace)
}

/// Whether alias group `group` names a lab: it has a lab part that is not [`NO_ISSUER_SLUG`].
fn names_issuer(group: &str) -> bool {
    group.split_once('@').is_some_and(|(_, lab)| lab != NO_ISSUER_SLUG)
}

/// The labels of sources `src_ids` as `reader` may see them ([`src_label_shown`]), by source id.
/// Unknown ids are left out; a source with no label maps to None.
pub async fn src_labels(
    conn: &mut PgConnection,
    reader: &impl Reader,
    src_ids: &[String],
) -> Result<HashMap<String, Option<String>>> {
    if src_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, String, Option<String>, Option<Uuid>)> =
        sqlx::query_as("select id, kind, label, document_id from src where id = any($1)")
            .bind(src_ids)
            .fetch_all(&mut *conn)
            .await?;
    let docs: Vec<Uuid> = rows
        .iter()
        .filter_map(|r| r.3)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let issuers = document_issuers(conn, &docs).await?;
    Ok(rows
        .into_iter()
        .map(|(id, kind, label, document)| {
            let issuer = document.and_then(|d| issuers.get(&d));
            let shown = label.map(|l| src_label_shown(issuer, reader, &kind, &l).into_owned());
            (id, shown)
        })
        .collect())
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

/// A FHIR import label (`"<connection> · <resource type> · <day>"`, written by the FHIR importer)
/// with its connection replaced by [`NO_FHIR_ISSUER`]: `"FHIR import · Observation · 2026-09-14"`.
/// Only the resource type and day at the label's end are kept, so a connection name that holds the
/// separator itself never shows.
pub fn fhir_label_without_issuer(label: &str) -> String {
    let mut parts = label.rsplit(" · ");
    let mut tail = Vec::new();
    if let Some(day) = parts.next().filter(|d| is_date(d) || *d == "no date") {
        tail.push(day);
        if let Some(rtype) = parts
            .next()
            .filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_alphanumeric()))
        {
            tail.push(rtype);
        }
    }
    tail.push(NO_FHIR_ISSUER);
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

/// The sources of a group's rows that the reader may not see, by what they still count for in the
/// group's name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HiddenSources {
    /// Count as if their rows were not there.
    pub ignored: Vec<String>,
    /// Can only hide the lab: their documents add their scope, and never stand in for the document
    /// that no other row has.
    pub withheld: Vec<String>,
}

/// Whether `reader` sees the lab of a group that needs `needs`: the one check behind every name.
fn lab_shown(reader: &impl Reader, needs: &[&'static str]) -> bool {
    reader.names_issuers() && needs.iter().all(|s| reader.may(s))
}

/// Alias groups of profile `profile_id` as `reader` may see them, by group: the one rule for the
/// lab part of a group, on a row ([`shown_groups`]), in an answer that names groups and when a
/// reader names one ([`groups_named`]). The lab part of a group shows only when the reader may see
/// the issuer of every document a row of the group was read from; a group no document stands
/// behind shows it only to a reader of lab reports.
pub async fn groups_shown(
    conn: &mut PgConnection,
    reader: &impl Reader,
    profile_id: Uuid,
    groups: &[String],
) -> Result<BTreeMap<String, String>> {
    groups_shown_at(conn, reader, profile_id, groups, None, &HiddenSources::default()).await
}

/// [`groups_shown`] as the store stood at `as_of`: only rows recorded by then count, so every page
/// of an answer pinned to one moment shows (and folds) its groups the same way, whatever was
/// imported between pages. A row recorded later is not returned on those pages either. None judges
/// by every row. The rows of the sources `hidden` count as [`HiddenSources`] says; the caller finds
/// them among [`sources_of_groups`].
pub async fn groups_shown_at(
    conn: &mut PgConnection,
    reader: &impl Reader,
    profile_id: Uuid,
    groups: &[String],
    as_of: Option<DateTime<Utc>>,
    hidden: &HiddenSources,
) -> Result<BTreeMap<String, String>> {
    groups_shown_with(conn, reader, profile_id, groups, as_of, None, hidden).await
}

/// The sources of every row in those of `groups` that name a lab, for the `hidden` of
/// [`groups_shown_at`]. Empty when no row can change how `reader` sees them: a reader shown no
/// issuers never sees the lab, and one who may read lab reports and every document behind the groups
/// always does.
pub async fn sources_of_groups<'a>(
    conn: &mut PgConnection,
    reader: &impl Reader,
    profile_id: Uuid,
    groups: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<String>> {
    let with_lab: BTreeSet<&str> = groups.into_iter().filter(|g| names_issuer(g)).collect();
    if with_lab.is_empty() || !reader.names_issuers() {
        return Ok(Vec::new());
    }
    let with_lab: Vec<&str> = with_lab.into_iter().collect();
    if reader.may(NO_DOCUMENT_SCOPE) {
        let types: Vec<(Option<String>, bool)> = sqlx::query_as(AssertSqlSafe(format!(
            "select distinct d.doc_type, {CGM_SQL} from observation o join document d on d.id = o.document_id \
             where o.profile_id = $1 and o.alias_group = any($2)"
        )))
        .bind(profile_id)
        .bind(&with_lab)
        .fetch_all(&mut *conn)
        .await?;
        let needs: Vec<&'static str> = types.iter().map(|(t, cgm)| scope_for(t.as_deref(), *cgm)).collect();
        if lab_shown(reader, &needs) {
            return Ok(Vec::new());
        }
    }
    Ok(
        sqlx::query_scalar("select distinct src_id from observation where profile_id = $1 and alias_group = any($2)")
            .bind(profile_id)
            .bind(&with_lab)
            .fetch_all(conn)
            .await?,
    )
}

/// The sources of every row in the groups that `named` can stand for, for the `hidden` of
/// [`groups_named_without`]. Never cut short as [`sources_of_groups`] is: they also decide whether a group has
/// a row the reader may read, whoever sees its lab.
pub async fn sources_named(conn: &mut PgConnection, profile_id: Uuid, named: &str) -> Result<Vec<String>> {
    let Some(pattern) = named_pattern(named) else {
        return Ok(Vec::new());
    };
    Ok(
        sqlx::query_scalar("select distinct src_id from observation where profile_id = $1 and alias_group like $2")
            .bind(profile_id)
            .bind(pattern)
            .fetch_all(conn)
            .await?,
    )
}

/// The LIKE pattern of the groups that `named` can stand for. None for a group with no lab part.
fn named_pattern(named: &str) -> Option<String> {
    // the name is matched as written
    let like = |s: &str| s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
    match named.strip_suffix(&format!("@{NO_ISSUER_SLUG}")) {
        Some(name) => Some(format!("{}@%", like(name))),
        None => names_issuer(named).then(|| like(named)),
    }
}

/// The rule behind [`groups_shown_at`]. `held` is the scope of a document whose row still waits in
/// review: it stands behind its group beside the documents of the stored rows.
async fn groups_shown_with(
    conn: &mut PgConnection,
    reader: &impl Reader,
    profile_id: Uuid,
    groups: &[String],
    as_of: Option<DateTime<Utc>>,
    held: Option<&'static str>,
    hidden: &HiddenSources,
) -> Result<BTreeMap<String, String>> {
    let mut out: BTreeMap<String, String> = groups.iter().map(|g| (g.clone(), g.clone())).collect();
    let with_lab: Vec<&String> = groups.iter().filter(|g| names_issuer(g)).collect();
    if with_lab.is_empty() {
        return Ok(out);
    }
    let rows: Vec<(String, Option<String>, bool, bool)> = sqlx::query_as(AssertSqlSafe(format!(
        "select distinct o.alias_group, d.doc_type, {CGM_SQL}, o.src_id = any($5) from observation o \
         join document d on d.id = o.document_id where o.profile_id = $1 and o.alias_group = any($2) \
         and (cast($3 as timestamptz) is null or o.recorded_at <= cast($3 as timestamptz)) \
         and o.src_id <> all($4)"
    )))
    .bind(profile_id)
    .bind(&with_lab)
    .bind(as_of)
    .bind(&hidden.ignored)
    .bind(&hidden.withheld)
    .fetch_all(conn)
    .await?;
    let mut scopes: BTreeMap<&str, Vec<&'static str>> = with_lab.iter().map(|g| (g.as_str(), Vec::new())).collect();
    // the groups with a document behind a row that is not withheld
    let mut documented: BTreeSet<&str> = BTreeSet::new();
    for (group, doc_type, cgm, withheld) in &rows {
        if let Some(s) = scopes.get_mut(group.as_str()) {
            s.push(scope_for(doc_type.as_deref(), *cgm));
            if !withheld {
                documented.insert(group.as_str());
            }
        }
    }
    for (group, mut needs) in scopes {
        needs.extend(held);
        if held.is_none() && !documented.contains(group) {
            needs.push(NO_DOCUMENT_SCOPE);
        }
        needs.sort_unstable();
        needs.dedup();
        // every scope is asked first: a group that stays hidden records no read
        if lab_shown(reader, &needs) {
            needs.iter().for_each(|s| reader.record(s));
        } else {
            out.insert(group.to_string(), group_without_issuer(group));
        }
    }
    Ok(out)
}

/// [`groups_shown`] for the groups of the rows an answer returns, so each row shows its group by the
/// same rule as a reply that names the group. Call it on those rows only: a shown lab records a read.
pub async fn shown_groups<'a>(
    conn: &mut PgConnection,
    reader: &impl Reader,
    profile_id: Uuid,
    groups: impl IntoIterator<Item = &'a str>,
) -> Result<GroupsShown> {
    shown_groups_at(conn, reader, profile_id, groups, None, &HiddenSources::default()).await
}

/// The group of a fact a review item holds, read from the document of `held`: shown as the accepted
/// row would show it, so the first row of a group is judged by its own document. A fact with no
/// document is judged as [`shown_groups`] judges it.
pub async fn held_group(
    conn: &mut PgConnection,
    reader: &impl Reader,
    profile_id: Uuid,
    group: &str,
    held: Option<&DocIssuer>,
) -> Result<GroupsShown> {
    let groups = [group.to_owned()];
    let scope = held.map(DocIssuer::scope);
    Ok(GroupsShown(
        groups_shown_with(
            conn,
            reader,
            profile_id,
            &groups,
            None,
            scope,
            &HiddenSources::default(),
        )
        .await?,
    ))
}

/// [`shown_groups`] as the store stood at `as_of` ([`groups_shown_at`]).
pub async fn shown_groups_at<'a>(
    conn: &mut PgConnection,
    reader: &impl Reader,
    profile_id: Uuid,
    groups: impl IntoIterator<Item = &'a str>,
    as_of: Option<DateTime<Utc>>,
    hidden: &HiddenSources,
) -> Result<GroupsShown> {
    let groups: Vec<String> = groups
        .into_iter()
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    Ok(GroupsShown(
        groups_shown_at(conn, reader, profile_id, &groups, as_of, hidden).await?,
    ))
}

/// The alias groups behind group `named`, a group the reader typed (a list filter, a trend code),
/// chosen so the answer tells the reader nothing about an issuer they may not see:
/// - `name@provider`, a group whose lab part is hidden: every `name@<lab>` group the reader sees as
///   `name@provider` ([`groups_shown`]), and `name@provider` itself. The reader opens the series it
///   was shown without learning which lab, or how many, stand behind it.
/// - `name@<lab>`: that group only when the reader sees it with its lab. A lab the reader may not see
///   reads as a group that does not exist, so guessing lab names confirms nothing.
/// - a group with no lab part: None, the caller looks it up as usual.
///
/// Only a group with at least one row the reader may read is kept: `visible(category, sensitive)`
/// says which rows (current ones, or as known at `as_of`). Nothing is recorded: the check shows no
/// issuer, and each row shown later records its own read.
pub async fn groups_named(
    conn: &mut PgConnection,
    reader: &impl Reader,
    profile_id: Uuid,
    named: &str,
    as_of: Option<DateTime<Utc>>,
    visible: impl Fn(&str, bool) -> bool,
) -> Result<Option<Vec<String>>> {
    let hidden = HiddenSources::default();
    groups_named_without(conn, reader, profile_id, named, as_of, &hidden, visible).await
}

/// [`groups_named`], with the rows of the sources `hidden` counted as in [`groups_shown_at`].
pub async fn groups_named_without(
    conn: &mut PgConnection,
    reader: &impl Reader,
    profile_id: Uuid,
    named: &str,
    as_of: Option<DateTime<Utc>>,
    hidden: &HiddenSources,
    visible: impl Fn(&str, bool) -> bool,
) -> Result<Option<Vec<String>>> {
    let Some(pattern) = named_pattern(named) else {
        return Ok(None);
    };
    let rows: Vec<(String, String, bool)> = sqlx::query_as(AssertSqlSafe(format!(
        "select distinct alias_group, category, sensitivity <> '{{}}' from observation \
         where profile_id = $1 and alias_group like $2 and src_id <> all($4) and {}",
        crate::lifecycle::visible_sql("", "$3")
    )))
    .bind(profile_id)
    .bind(pattern)
    .bind(as_of)
    .bind(&hidden.ignored)
    .fetch_all(&mut *conn)
    .await?;
    let candidates: Vec<String> = rows
        .into_iter()
        .filter(|(_, category, sensitive)| visible(category, *sensitive))
        .map(|(group, _, _)| group)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let seen = groups_shown_at(conn, &Quiet(reader), profile_id, &candidates, as_of, hidden).await?;
    Ok(Some(
        seen.into_iter().filter(|(_, s)| s == named).map(|(g, _)| g).collect(),
    ))
}

/// The extractor that read a value (`extraction_run.extractor` and its version), as `reader` may see
/// it. A vendor template is named after its lab (`template:es/labnorte`), so its id and version show
/// only with the scope of the document it read; otherwise it reads `template`.
pub fn parser_shown(issuer: Option<&DocIssuer>, reader: &impl Reader, extractor: &str, version: &str) -> String {
    if extractor.starts_with(TEMPLATE_EXTRACTOR)
        && !reader.shows_name(issuer.map_or(NO_DOCUMENT_SCOPE, DocIssuer::scope))
    {
        return "template".into();
    }
    format!("{extractor} {version}")
}

/// The prefix of a vendor template's extractor name (`ingest_pdf::templates`).
const TEMPLATE_EXTRACTOR: &str = "template:";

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
    fn a_fhir_label_without_its_connection_keeps_the_type_and_day() {
        assert_eq!(
            fhir_label_without_issuer("Hospital Norte · Observation · 2026-09-14"),
            "FHIR import · Observation · 2026-09-14"
        );
        assert_eq!(
            fhir_label_without_issuer("Portal · Norte · Condition · no date"),
            "FHIR import · Condition · no date"
        );
        assert_eq!(fhir_label_without_issuer("Hospital Norte"), "FHIR import");
    }

    #[test]
    fn an_issuer_with_no_document_shows_only_to_a_lab_reader() {
        let vitals: Scopes = ["read:vitals".to_string()].into_iter().collect();
        let labs: Scopes = ["read:labs".to_string()].into_iter().collect();
        assert_eq!(
            src_label_shown(
                None,
                &vitals,
                "fhir_import",
                "Hospital Norte · Observation · 2026-09-14"
            ),
            "FHIR import · Observation · 2026-09-14"
        );
        assert_eq!(
            src_label_shown(None, &labs, "fhir_import", "Hospital Norte · Observation · 2026-09-14"),
            "Hospital Norte · Observation · 2026-09-14"
        );
        assert_eq!(src_label_shown(None, &vitals, "manual", "manual"), "manual");
    }

    #[test]
    fn a_template_names_its_lab_only_with_the_documents_scope() {
        let lab = DocIssuer::new(Some("LabNorte".into()), Some("lab_report"), false);
        let vitals: Scopes = ["read:vitals".to_string()].into_iter().collect();
        let labs: Scopes = ["read:labs".to_string()].into_iter().collect();
        assert_eq!(
            parser_shown(Some(&lab), &vitals, "template:labnorte-es", "1"),
            "template"
        );
        assert_eq!(parser_shown(None, &vitals, "template:labnorte-es", "1"), "template");
        assert_eq!(
            parser_shown(Some(&lab), &labs, "template:labnorte-es", "1"),
            "template:labnorte-es 1"
        );
        assert_eq!(
            parser_shown(Some(&lab), &vitals, "rules:generic-table", "3"),
            "rules:generic-table 3"
        );
    }

    /// A reader that holds every scope but is shown no issuer names (pseudonymous or minimal mode).
    struct Masked(Scopes);

    impl Reader for Masked {
        fn may(&self, scope: &str) -> bool {
            self.0.contains(scope)
        }

        fn names_issuers(&self) -> bool {
            false
        }
    }

    #[test]
    fn a_reader_shown_no_issuer_names_sees_none_inside_a_string() {
        let lab = DocIssuer::new(Some("LabNorte".into()), Some("lab_report"), false);
        let masked = Masked(["read:labs".to_string()].into_iter().collect());
        assert_eq!(
            parser_shown(Some(&lab), &masked, "template:es/labnorte", "1.0"),
            "template"
        );
        assert_eq!(
            lab.label(&masked, "LabNorte · 2026-09-14 · p1"),
            "Lab report · 2026-09-14 · p1"
        );
        assert_eq!(
            src_label_shown(
                None,
                &masked,
                "fhir_import",
                "Hospital Norte · Observation · 2026-09-14"
            ),
            "FHIR import · Observation · 2026-09-14"
        );
        // under its own key the name still reaches the identity boundary, which shows the role
        assert_eq!(lab.shown(&masked), Some("LabNorte"));
    }

    #[test]
    fn a_group_the_map_was_not_built_for_hides_its_lab() {
        let none = GroupsShown::default();
        assert_eq!(none.group_shown("pulso@labnorte"), "pulso@provider");
        assert_eq!(none.group_shown("pulso@provider"), "pulso@provider");
        assert_eq!(none.group_shown("ldl_c"), "ldl_c");
        let shown = GroupsShown([("pulso@labnorte".to_string(), "pulso@labnorte".to_string())].into());
        assert_eq!(shown.group_shown("pulso@labnorte"), "pulso@labnorte");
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
    }
}
