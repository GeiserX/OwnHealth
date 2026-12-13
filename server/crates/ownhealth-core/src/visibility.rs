//! One visibility decision for each fact and its dependencies.
//!
//! Every output that carries profile facts (a REST body, an MCP answer, a review payload, a count,
//! a hash) decides what its caller may see with one [`Audience`]. An audience is bound to one caller on
//! one profile and is built only from that caller's [`Permission`]. It answers one question: may
//! this caller see this [`Fact`]? A fact is a domain (labs, vitals, records, ...) plus whether it is
//! sensitive. A derived value (a flag, a count, a duplicate match, a calculator result, a review
//! diff) is visible only when every fact it depends on is visible ([`Audience::sees_all`]).
//!
//! The same decision runs in Rust ([`Audience::sees`]) and in SQL ([`Audience::observation_sql`],
//! [`Audience::document_sql`]). Both are generated from one definition: the observation categories
//! ([`crate::observations::category_scope`]) and the document classifier
//! ([`crate::documents::scope_for`]). A query filters with the SQL form *before* it sorts, groups,
//! matches, counts or limits, so a hidden row never shapes what the caller sees.
//!
//! [`Shown`] is a list an audience produced. Only an audience can make one, so a function that takes
//! `Shown<T>` cannot be handed rows nobody filtered.
//!
//! [`surfaces`] declares the visibility policy of every HTTP route and MCP tool. A test in each
//! transport crate lists the routes and tools that actually exist and fails when one has no
//! declared policy.

use std::collections::BTreeSet;

use crate::access::{Permission, Scopes};
use crate::documents;
use crate::observations;

pub mod surfaces;

/// A read domain: the read scope that gates one kind of fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Domain {
    Summary,
    Labs,
    Vitals,
    Wearables,
    Records,
    Genome,
}

impl Domain {
    pub const ALL: [Domain; 6] = [
        Domain::Summary,
        Domain::Labs,
        Domain::Vitals,
        Domain::Wearables,
        Domain::Records,
        Domain::Genome,
    ];

    /// The read scope of this domain.
    pub fn scope(self) -> &'static str {
        match self {
            Domain::Summary => "read:summary",
            Domain::Labs => "read:labs",
            Domain::Vitals => "read:vitals",
            Domain::Wearables => "read:wearables",
            Domain::Records => "read:records",
            Domain::Genome => "read:genome",
        }
    }

    /// The domain of a read scope; None for a scope that is not a domain (read:sensitive,
    /// read:genome_raw, read:documents_text, write:propose).
    pub fn of_scope(scope: &str) -> Option<Domain> {
        Domain::ALL.into_iter().find(|d| d.scope() == scope)
    }

    /// The domain of a stored observation category, by [`observations::category_scope`].
    pub fn of_observation(category: &str) -> Domain {
        Domain::of_scope(observations::category_scope(category)).unwrap_or(Domain::Labs)
    }

    /// The domain of a document, by [`documents::scope_for`].
    pub fn of_document(doc_type: Option<&str>, cgm: bool) -> Domain {
        Domain::of_scope(documents::scope_for(doc_type, cgm)).unwrap_or(Domain::Records)
    }
}

/// What one fact needs before a caller may see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fact {
    pub domain: Domain,
    pub sensitive: bool,
}

impl Fact {
    pub fn new(domain: Domain, sensitive: bool) -> Fact {
        Fact { domain, sensitive }
    }

    /// An observation of `category`; sensitive when its sensitivity list is not empty.
    pub fn observation(category: &str, sensitive: bool) -> Fact {
        Fact::new(Domain::of_observation(category), sensitive)
    }

    /// A document of `doc_type` (`cgm`: its flags hold a CGM import), sensitive by
    /// [`documents::document_is_sensitive`].
    pub fn document(doc_type: Option<&str>, cgm: bool, sensitive: bool) -> Fact {
        Fact::new(Domain::of_document(doc_type, cgm), sensitive)
    }
}

/// One caller's visibility on one profile (an audience). Built only from a [`Permission`]; see the module docs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Audience {
    /// The domains the caller may read.
    domains: BTreeSet<Domain>,
    /// The domains whose sensitive facts the caller may also read
    /// ([`Permission::may_read_sensitive`]).
    sensitive: BTreeSet<Domain>,
}

impl Audience {
    /// The audience of `perm`. Like [`Permission::read_scopes`], it records an emergency read when
    /// emergency access added a scope: an audience stands for a read whose answer depends on every
    /// scope the caller holds.
    pub fn of(perm: &Permission) -> Audience {
        let scopes = perm.read_scopes();
        Audience::build(scopes, |d| perm.may_read_sensitive(d.scope()))
    }

    /// The audience of `perm` without recording any emergency read: for a check whose answer the
    /// caller does not see (a refusal decided before any fact is read).
    pub fn peek(perm: &Permission) -> Audience {
        Audience::build(&perm.scopes, |d| perm.may_read_sensitive(d.scope()))
    }

    /// An audience for a bare scope set, where read:sensitive covers every domain held. It cannot
    /// apply the same-source rule of [`Permission::may_read_sensitive`]: a caller whose
    /// read:sensitive comes from an emergency grant on other domains would see sensitive facts of
    /// every domain. Use it only for scopes that come from one source (one token's scopes, or
    /// [`crate::access::all_scopes`] for an internal everyone-view) and for tests. A request
    /// handler that has a [`Permission`] uses [`Audience::of`].
    pub fn of_scopes(scopes: &Scopes) -> Audience {
        Audience::build(scopes, |d| crate::access::grants_sensitive(scopes, d.scope()))
    }

    fn build(scopes: &Scopes, sensitive: impl Fn(Domain) -> bool) -> Audience {
        let domains: BTreeSet<Domain> = Domain::ALL.into_iter().filter(|d| scopes.contains(d.scope())).collect();
        let sensitive = domains.iter().copied().filter(|d| sensitive(*d)).collect();
        Audience { domains, sensitive }
    }

    /// Whether the caller may read `domain` at all.
    pub fn has(&self, domain: Domain) -> bool {
        self.domains.contains(&domain)
    }

    /// The one decision: the domain's scope, and for a sensitive fact read:sensitive from the same
    /// permission source.
    pub fn sees(&self, fact: Fact) -> bool {
        self.has(fact.domain) && (!fact.sensitive || self.sensitive.contains(&fact.domain))
    }

    /// Whether the caller sees a value derived from `facts`: every one of them. An empty list is
    /// visible (a value that depends on no fact).
    pub fn sees_all(&self, facts: impl IntoIterator<Item = Fact>) -> bool {
        facts.into_iter().all(|f| self.sees(f))
    }

    /// Keep the items the caller sees. `facts` lists what an item depends on; None means the item
    /// could not be classified, and an unclassified item is never shown.
    pub fn shown<T, I>(&self, items: impl IntoIterator<Item = T>, facts: impl Fn(&T) -> Option<I>) -> Shown<T>
    where
        I: IntoIterator<Item = Fact>,
    {
        Shown {
            items: items
                .into_iter()
                .filter(|item| facts(item).is_some_and(|f| self.sees_all(f)))
                .collect(),
        }
    }

    /// [`Audience::sees`] for the observation row `alias`, as a SQL boolean. Generated from the same
    /// category table as [`Fact::observation`].
    pub fn observation_sql(&self, alias: &str) -> String {
        let mut by_domain: Vec<(Domain, Vec<&str>)> = Vec::new();
        for c in observations::CATEGORIES {
            let d = Domain::of_observation(c);
            match by_domain.iter_mut().find(|(x, _)| *x == d) {
                Some((_, cats)) => cats.push(c),
                None => by_domain.push((d, vec![c])),
            }
        }
        // a category outside the table falls back to labs, as category_scope does
        let listed: Vec<String> = observations::CATEGORIES.iter().map(|c| format!("'{c}'")).collect();
        let clauses: Vec<String> = by_domain
            .into_iter()
            .filter(|(d, _)| self.has(*d))
            .map(|(d, cats)| {
                let quoted: Vec<String> = cats.iter().map(|c| format!("'{c}'")).collect();
                let mut member = format!("{alias}.category in ({})", quoted.join(", "));
                if d == Domain::Labs {
                    member = format!("({member} or {alias}.category not in ({}))", listed.join(", "));
                }
                if self.sensitive.contains(&d) {
                    member
                } else {
                    format!("({member} and cardinality({alias}.sensitivity) = 0)")
                }
            })
            .collect();
        if clauses.is_empty() {
            "false".into()
        } else {
            format!("({})", clauses.join(" or "))
        }
    }

    /// [`Audience::sees`] for the document row `alias`, as a SQL boolean: its scope by
    /// [`documents::scope_for`], and [`documents::sensitive_document_sql`] for a caller who may
    /// not read that domain's sensitive facts.
    pub fn document_sql(&self, alias: &str) -> String {
        let scope = documents::scope_sql_for(alias);
        let clauses: Vec<String> = self
            .domains
            .iter()
            .map(|d| {
                let member = format!("{scope} = '{}'", d.scope());
                if self.sensitive.contains(d) {
                    format!("({member})")
                } else {
                    format!(
                        "({member} and not {})",
                        documents::sensitive_document_sql(&format!("{alias}.id"))
                    )
                }
            })
            .collect();
        if clauses.is_empty() {
            "false".into()
        } else {
            format!("({})", clauses.join(" or "))
        }
    }
}

/// Items an [`Audience`] let through. Only an audience makes one. This guards against a list
/// nobody filtered, not against a caller that lies about dependencies: an item whose `facts`
/// closure returns an empty list depends on no fact and is always shown.
#[derive(Debug, Clone, PartialEq)]
pub struct Shown<T> {
    items: Vec<T>,
}

impl<T> Shown<T> {
    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn iter(&self) -> std::slice::Iter<'_, T> {
        self.items.iter()
    }

    pub fn into_vec(self) -> Vec<T> {
        self.items
    }
}

impl<T> IntoIterator for Shown<T> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;
    fn into_iter(self) -> Self::IntoIter {
        self.items.into_iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::scope_set;

    fn audience(scopes: &[&str]) -> Audience {
        Audience::of_scopes(&scope_set(scopes.iter().copied()))
    }

    #[test]
    fn a_sensitive_fact_needs_its_domain_and_read_sensitive() {
        let labs = audience(&["read:summary", "read:labs"]);
        assert!(labs.sees(Fact::observation("laboratory", false)));
        assert!(!labs.sees(Fact::observation("laboratory", true)));
        assert!(!labs.sees(Fact::observation("exam", false)), "an exam row is vitals");
        assert!(!labs.sees(Fact::observation("survey", false)), "a survey row is vitals");
        let sens = audience(&["read:labs", "read:sensitive"]);
        assert!(sens.sees(Fact::observation("laboratory", true)));
        assert!(!sens.sees(Fact::observation("vital-signs", true)));
    }

    #[test]
    fn a_derived_value_needs_every_input_and_unclassified_items_stay_out() {
        let labs = audience(&["read:labs"]);
        let lab = Fact::observation("laboratory", false);
        let exam = Fact::observation("exam", false);
        assert!(labs.sees_all([lab]));
        assert!(!labs.sees_all([lab, exam]));
        assert!(labs.sees_all([]));
        let shown = labs.shown([1, 2, 3], |n| match n {
            1 => Some(vec![lab]),
            2 => Some(vec![lab, exam]),
            _ => None,
        });
        assert_eq!(shown.into_vec(), vec![1]);
    }

    #[test]
    fn documents_follow_the_document_classifier() {
        let records = audience(&["read:records"]);
        assert!(records.sees(Fact::document(Some("discharge"), false, false)));
        assert!(!records.sees(Fact::document(Some("lab_report"), false, false)));
        assert!(
            !records.sees(Fact::document(Some("other"), true, false)),
            "a CGM file is wearables"
        );
        assert!(!records.sees(Fact::document(Some("discharge"), false, true)));
    }

    /// The SQL form and the Rust form of the one decision agree on every category, sensitivity and
    /// scope set (documents: `tests/visibility.rs`).
    #[tokio::test]
    async fn sql_and_rust_decide_the_same() -> anyhow::Result<()> {
        let db = crate::testing::TestDb::empty().await?;
        let readers = [
            vec!["read:summary"],
            vec!["read:labs"],
            vec!["read:labs", "read:sensitive"],
            vec!["read:vitals", "read:sensitive"],
            vec!["read:records"],
            vec!["read:records", "read:sensitive", "read:wearables"],
            vec![
                "read:wearables",
                "read:labs",
                "read:vitals",
                "read:records",
                "read:genome",
            ],
        ];
        let mut audiences: Vec<(String, Audience)> =
            readers.iter().map(|s| (format!("{s:?}"), audience(s))).collect();
        // emergency access can grant read:sensitive for some held domains and not others
        for (name, domains, sensitive) in [
            (
                "labs+records, sensitive records only",
                vec![Domain::Labs, Domain::Records],
                vec![Domain::Records],
            ),
            (
                "labs+vitals, sensitive labs only",
                vec![Domain::Labs, Domain::Vitals],
                vec![Domain::Labs],
            ),
        ] {
            audiences.push((
                name.to_string(),
                Audience {
                    domains: domains.into_iter().collect(),
                    sensitive: sensitive.into_iter().collect(),
                },
            ));
        }
        let mut categories: Vec<&str> = observations::CATEGORIES.to_vec();
        categories.push("unknown-category");
        for (scopes, r) in &audiences {
            for cat in &categories {
                for sensitive in [false, true] {
                    let sens: Vec<&str> = if sensitive { vec!["mental_health"] } else { vec![] };
                    let sql = format!(
                        "select {} from (select $1::text as category, $2::text[] as sensitivity) o",
                        r.observation_sql("o")
                    );
                    let got: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                        .bind(cat)
                        .bind(&sens)
                        .fetch_one(&db.pool)
                        .await?;
                    assert_eq!(
                        got,
                        r.sees(Fact::observation(cat, sensitive)),
                        "{scopes:?} {cat} {sensitive}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn no_domain_means_no_row() {
        let none = audience(&["read:sensitive"]);
        assert_eq!(none.observation_sql("o"), "false");
        assert_eq!(none.document_sql("d"), "false");
    }
}
