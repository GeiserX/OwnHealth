//! Visits that an insurance claim shows and nothing on file covers: the third document gap, for a
//! person who turned it on (`source.config.claim_prompts` of a Blue Button connection, off by default).
//!
//! No database row holds a claim: a Blue Button pull keeps the claims in its sealed file and only
//! counts them. So the newest pull is read when a caller asks, and only for a caller who may open that
//! file. The items join the gaps document and the Due list after both were built and hashed: those
//! documents stay the same for every caller, and whoever may not open the file is told nothing.
//!
//! A claim is a clue, never a fact. Nothing here is stored, and of each claim only its days, its
//! provider's name and what tells a live claim from a withdrawn one are kept: no diagnosis, no
//! procedure, no amount leaves this module. What counts as one open visit:
//! - an institutional, professional, dental or vision claim. A pharmacy or equipment claim and one that
//!   only an independent laboratory billed are no visit;
//! - live: active, processed and not denied. The newest version of one id counts. A claim that another
//!   one replaces, and one that a negative claim takes back, do not. A claim is negative by its submitted
//!   total, or by its payment when no positive total stands beside it: with one, a payment below zero is
//!   a deductible above what the insurer pays;
//! - claims for one service are one: overlapping days with the same provider, or a clinician's claim
//!   inside a hospital's. All that starts on one day is one prompt, key `claim:<day>`, so a later pull
//!   keeps the person's decision;
//! - nothing on file for it: no visit on those days, and no dated document from them to `window_days`
//!   after. Providers are compared when both sides name one; a document without a provider counts only
//!   on the days themselves. A claim has the local day as printed, and a record has an instant with no
//!   time zone, so a record stands for every day that some place on Earth had at that instant.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufReader, Read};

use chrono::{DateTime, Duration, NaiveDate, Utc};
use ownhealth_core::Result;
use ownhealth_core::access::Permission;
use ownhealth_core::documents::{CLAIMS_ANSWERED, files_open, record_document_sql};
use serde::Deserialize;
use serde::de::{Deserializer, SeqAccess, Visitor};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::engine::iso;
use crate::gaps::{self, same_provider};

pub const RULE: &str = "claim_without_report";
/// The prefix of the key on the Due list (`gap:claim:<day>`).
pub const DUE_PREFIX: &str = "gap:claim:";

/// The longest provider name a prompt shows, in characters.
const NAME_MAX: usize = 120;

// --------------------------------------------------------------- one claim ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Live,
    /// Cancelled, denied, replaced or not processed: it shows no visit, but still replaces the claim it names.
    Gone,
    /// A negative claim: it takes another one back.
    Reversal,
    /// A draft, an error or a request for approval: it says nothing, about itself or another claim.
    Void,
}

/// What is kept of one claim.
#[derive(Debug, Clone)]
pub struct Claim {
    /// The file it was read from.
    file: Uuid,
    /// Its id, then its identifiers.
    ids: Vec<String>,
    updated: Option<DateTime<Utc>>,
    state: State,
    visit: bool,
    institutional: bool,
    /// Billed for a clinician's own office.
    office: bool,
    days: Option<(NaiveDate, NaiveDate)>,
    /// The name a prompt shows, and every name a record is compared with.
    provider: Option<String>,
    names: Vec<String>,
    /// The claims it replaces or takes back.
    older: Vec<String>,
    total: Option<i64>,
    paid: Option<i64>,
}

/// The fields of an ExplanationOfBenefit this module looks at. `diagnosis` and `procedure` are not
/// among them.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Eob {
    resource_type: Value,
    id: Value,
    identifier: Value,
    meta: Value,
    status: Value,
    r#type: Value,
    r#use: Value,
    outcome: Value,
    disposition: Value,
    billable_period: Value,
    provider: Value,
    facility: Value,
    care_team: Value,
    contained: Value,
    related: Value,
    adjudication: Value,
    total: Value,
    payment: Value,
    item: Value,
}

fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

/// The (system, code) pairs of a CodeableConcept, in lower case.
fn codes(v: &Value) -> Vec<(String, String)> {
    let lower = |v: &Value| v.as_str().unwrap_or_default().trim().to_lowercase();
    list(&v["coding"])
        .map(|c| (lower(&c["system"]), lower(&c["code"])))
        .collect()
}

fn has_code(v: &Value, wanted: &[&str]) -> bool {
    codes(v).iter().any(|(_, c)| wanted.contains(&c.as_str()))
}

/// The day of a FHIR date or dateTime. A year or a month alone names no day.
fn day(v: &Value) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(v.as_str()?.get(..10)?, "%Y-%m-%d").ok()
}

/// First and last day of a period. An end that is missing or before the start is the start.
fn period(v: &Value) -> Option<(NaiveDate, NaiveDate)> {
    let start = day(&v["start"])?;
    Some((start, day(&v["end"]).filter(|e| *e >= start).unwrap_or(start)))
}

/// The days of service: the claim's own period, else the days of its lines.
fn days(e: &Eob) -> Option<(NaiveDate, NaiveDate)> {
    period(&e.billable_period).or_else(|| {
        list(&e.item)
            .filter_map(|i| {
                day(&i["servicedDate"])
                    .map(|d| (d, d))
                    .or_else(|| period(&i["servicedPeriod"]))
            })
            .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
    })
}

/// One line of text, at most [`NAME_MAX`] characters; None when nothing is left.
fn clean(s: &str) -> Option<String> {
    let words: Vec<&str> = s
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect();
    let out: String = words.join(" ").chars().take(NAME_MAX).collect();
    (!out.is_empty()).then_some(out)
}

/// The name behind a reference: its display, else the name of the contained resource it points at.
fn name(reference: &Value, contained: &Value) -> Option<String> {
    if let Some(n) = reference["display"].as_str().and_then(clean) {
        return Some(n);
    }
    let id = reference["reference"].as_str()?.strip_prefix('#')?;
    let named = &list(contained).find(|c| c["id"].as_str() == Some(id))?["name"];
    if let Some(n) = named.as_str() {
        return clean(n);
    }
    let person = list(named).next()?;
    if let Some(n) = person["text"].as_str() {
        return clean(n);
    }
    let mut parts: Vec<&str> = list(&person["given"]).filter_map(Value::as_str).collect();
    parts.extend(person["family"].as_str());
    clean(&parts.join(" "))
}

/// An amount in cents.
fn cents(v: &Value) -> Option<i64> {
    v["value"].as_f64().map(|x| (x * 100.0).round() as i64)
}

/// Whether a disposition says that the whole claim was denied. A "not" or a "partially" counts only when it
/// is said of the denial: "Not denied", "Partially denied" and "Denied in part" are none, "Denied: service
/// not covered" is one. "Denied in Part B" names a part of Medicare, so it is one too. "Claim denied
/// (partially)" sets the word apart, and it counts when it stands there alone. "Not all services were denied"
/// and "Some services were denied" are none either, while in "Not all records were received and the claim was
/// denied" the "not all" is said of something else. So is "Claim denied for some services" none, and "Claim
/// denied for some reason" is one.
fn says_denied(said: &str) -> bool {
    // what can stand between the two, as in "has not yet been denied"
    const BETWEEN: [&str; 10] = [
        "be",
        "been",
        "being",
        "yet",
        "fully",
        "completely",
        "entirely",
        "or",
        "denied",
        "rejected",
    ];
    // a part of the services, as "not all"
    const SOME: [&str; 4] = ["some", "several", "many", "most"];
    // what can stand between "not all" or "some" and the denial beside those, as in "not all of the services
    // were denied"
    const COUNTED: [&str; 24] = [
        "of",
        "the",
        "only",
        "claim",
        "claims",
        "line",
        "lines",
        "item",
        "items",
        "service",
        "services",
        "charge",
        "charges",
        "procedure",
        "procedures",
        "billed",
        "submitted",
        "was",
        "were",
        "is",
        "are",
        "has",
        "have",
        "had",
    ];
    let said = said.to_lowercase();
    let clauses: Vec<Vec<&str>> = said
        .split(['.', ',', ';', ':', '!', '?', '(', ')', '\n'])
        .map(|clause| {
            clause
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty())
                .collect()
        })
        .filter(|words: &Vec<&str>| !words.is_empty())
        .collect();
    let (mut found, mut limited) = (false, false);
    for (at, words) in clauses.iter().enumerate() {
        // the last word so far that is not one of those, also one set apart: "Claim (partially) denied"
        let mut before = match at.checked_sub(1).map(|i| clauses[i].as_slice()) {
            Some([word @ ("partial" | "partially" | "partly")]) => *word,
            _ => "",
        };
        // a "not all" or a "some" that can still be said of a denial
        let mut some = false;
        for (i, word) in words.iter().copied().enumerate() {
            some = match word {
                "all" | "every" if i > 0 && words[i - 1] == "not" => true,
                _ if SOME.contains(&word) => true,
                _ => some && (BETWEEN.contains(&word) || COUNTED.contains(&word)),
            };
            if !BETWEEN.contains(&word) {
                before = word;
            }
            if !["denied", "rejected"].contains(&word) {
                continue;
            }
            found = true;
            limited |= some
                || ["not", "partial", "partially", "partly"].contains(&before)
                || match &words[i + 1..] {
                    [] => matches!(
                        clauses.get(at + 1).map(Vec::as_slice),
                        Some(["partial" | "partially" | "partly"] | ["in", "part"])
                    ),
                    ["in", "part", "a" | "b" | "c" | "d", ..] => false,
                    ["in", "part", ..] | ["partially" | "partly", ..] => true,
                    // "denied for some services", and nothing else after it
                    ["for", few, counted @ ..] if SOME.contains(few) => {
                        !counted.is_empty() && counted.iter().all(|word| COUNTED.contains(word))
                    }
                    _ => false,
                };
        }
    }
    found && !limited
}

fn denied(e: &Eob) -> bool {
    // The payment status of the CARIN profile speaks for the whole claim. A denial reason speaks only for an
    // amount, and the free text can be about one line ("Paid; line 2 denied"): both count only without it.
    let status = &e.payment["type"];
    if has_code(status, &["denied"]) {
        return true;
    }
    if has_code(status, &["paid", "partiallypaid"]) {
        return false;
    }
    if says_denied(e.disposition.as_str().unwrap_or_default()) {
        return true;
    }
    let refused = |a: &Value| list(a).any(|x| has_code(&x["category"], &["denialreason"]));
    let mut lines = list(&e.item).peekable();
    refused(&e.adjudication) || (lines.peek().is_some() && lines.all(|i| refused(&i["adjudication"])))
}

/// The ids by which a `related` entry names its claim.
fn named_claim(related: &Value) -> Vec<String> {
    let claim = &related["claim"];
    let id = claim["reference"]
        .as_str()
        .and_then(|r| r.split("/_history/").next()?.rsplit('/').next());
    id.into_iter()
        .chain(claim["identifier"]["value"].as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Reduce one resource; None when it is no claim.
fn reduce(e: &Eob) -> Option<Claim> {
    if e.resource_type != "ExplanationOfBenefit" {
        return None;
    }
    let kinds = codes(&e.r#type);
    let is = |wanted: &[&str]| kinds.iter().any(|(_, c)| wanted.contains(&c.as_str()));
    let goods = is(&["pharmacy", "pde", "dme"])
        || kinds
            .iter()
            .any(|(s, c)| s.contains("nch_clm_type_cd") && ["81", "82"].contains(&c.as_str()));
    let institutional = is(&["institutional", "inpatient", "outpatient", "snf", "hha", "hospice"]);
    let places: Vec<String> = list(&e.item)
        .flat_map(|i| codes(&i["locationCodeableConcept"]))
        .filter(|(system, _)| system.contains("place"))
        .map(|(_, code)| code)
        .collect();
    // place of service 81: an independent laboratory; 11: an office
    let laboratory = !places.is_empty() && places.iter().all(|c| c == "81");

    let total = list(&e.total)
        .find(|t| has_code(&t["category"], &["submitted"]))
        .and_then(|t| cents(&t["amount"]));
    let paid = cents(&e.payment["amount"]);

    let mut older = Vec::new();
    let mut replaced = false;
    let mut related = Vec::new();
    for r in list(&e.related) {
        if has_code(&r["relationship"], &["prior", "priorclaim", "replaces"]) {
            older.extend(named_claim(r));
        } else if has_code(&r["relationship"], &["replacedby"]) {
            replaced = true;
        } else if !has_code(&r["relationship"], &["associated"]) {
            related.extend(named_claim(r));
        }
    }
    let status = e.status.as_str().unwrap_or_default();
    let state = if !["active", "cancelled"].contains(&status) || e.r#use.as_str().is_some_and(|u| u != "claim") {
        State::Void
    } else if total.is_some_and(|x| x < 0) || (paid.is_some_and(|x| x < 0) && total.is_none_or(|x| x == 0)) {
        older.append(&mut related);
        State::Reversal
    } else if status == "cancelled"
        || replaced
        || !["complete", "partial"].contains(&e.outcome.as_str().unwrap_or_default())
        || denied(e)
    {
        State::Gone
    } else {
        State::Live
    };

    let provider = name(&e.provider, &e.contained).or_else(|| name(&e.facility, &e.contained));
    let mut names: Vec<String> = [&e.provider, &e.facility]
        .into_iter()
        // who referred or prescribed did not see the person that day
        .chain(
            list(&e.care_team)
                .filter(|m| !has_code(&m["role"], &["referring", "prescribing"]))
                .map(|m| &m["provider"]),
        )
        .filter_map(|r| name(r, &e.contained))
        .collect();
    names.sort();
    names.dedup();
    Some(Claim {
        file: Uuid::nil(),
        ids: e
            .id
            .as_str()
            .into_iter()
            .chain(list(&e.identifier).filter_map(|i| i["value"].as_str()))
            .map(str::to_string)
            .collect(),
        updated: e.meta["lastUpdated"]
            .as_str()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc)),
        state,
        visit: !goods && !laboratory && (institutional || is(&["professional", "oral", "vision", "carrier"])),
        institutional,
        office: places.iter().any(|c| c == "11"),
        days: days(e),
        provider,
        names,
        older,
        total,
        paid,
    })
}

#[derive(Deserialize)]
struct Entry {
    #[serde(default)]
    resource: Option<Eob>,
}

#[derive(Deserialize)]
struct Bundle {
    #[serde(default, deserialize_with = "reduced")]
    entry: Vec<Claim>,
}

/// Reduce the entries one at a time, so a large pull is never held whole.
fn reduced<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Vec<Claim>, D::Error> {
    struct Entries;
    impl<'de> Visitor<'de> for Entries {
        type Value = Vec<Claim>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("the entries of a bundle")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(e) = seq.next_element::<Entry>()? {
                out.extend(e.resource.as_ref().and_then(reduce));
            }
            Ok(out)
        }
    }
    d.deserialize_seq(Entries)
}

/// The claims of one pull's file. Blocking: it reads and parses the whole file.
pub fn read(from: impl Read, file: Uuid) -> serde_json::Result<Vec<Claim>> {
    let mut claims = serde_json::from_reader::<_, Bundle>(BufReader::new(from))?.entry;
    for c in &mut claims {
        c.file = file;
    }
    Ok(claims)
}

// -------------------------------------------------------------- the visits ----

/// One visit the live claims show.
#[derive(Debug, Clone)]
struct Visit {
    start: NaiveDate,
    end: NaiveDate,
    provider: Option<String>,
    names: Vec<String>,
    /// Whether `provider` comes from a hospital's claim.
    institutional: bool,
    files: BTreeSet<Uuid>,
}

fn overlap(a: (NaiveDate, NaiveDate), b: (NaiveDate, NaiveDate)) -> bool {
    a.0 <= b.1 && b.0 <= a.1
}

fn share_a_name(a: &[String], b: &[String]) -> bool {
    a.iter().any(|x| b.iter().any(|y| same_provider(x, y)))
}

/// The live claims with a day, after replacements and reversals.
fn standing(claims: Vec<Claim>) -> Vec<(Claim, (NaiveDate, NaiveDate))> {
    // the newest version of each id; of two equally new ones, the one that is not live
    let mut newest: HashMap<String, Claim> = HashMap::new();
    let mut kept = Vec::new();
    for c in claims {
        let Some(id) = c.ids.first().cloned() else {
            kept.push(c);
            continue;
        };
        let rank = |c: &Claim| (c.updated, c.state != State::Live);
        let older = newest.get(&id).is_some_and(|other| rank(other) >= rank(&c));
        if !older {
            newest.insert(id, c);
        }
    }
    kept.extend(newest.into_values());
    // one order, whatever order the pull came in
    kept.sort_by(|a, b| {
        (a.days, !a.institutional, &a.provider, &a.ids).cmp(&(b.days, !b.institutional, &b.provider, &b.ids))
    });

    let mut by_id: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, c) in kept.iter().enumerate() {
        for id in &c.ids {
            by_id.entry(id.as_str()).or_default().push(i);
        }
    }
    let mut gone: HashSet<usize> = HashSet::new();
    for (i, c) in kept.iter().enumerate().filter(|(_, c)| c.state != State::Void) {
        let named: Vec<usize> = c
            .older
            .iter()
            .filter_map(|id| by_id.get(id.as_str()))
            .flatten()
            .copied()
            .filter(|j| *j != i)
            .collect();
        if c.state == State::Reversal && named.is_empty() {
            // it names no claim on file: it takes back one like it, with the opposite amount;
            // an amount of zero, total or payment, says nothing about which claim that is
            let opposite = |a: Option<i64>, b: Option<i64>| a.zip(b.filter(|b| *b != 0)).map(|(a, b)| a == -b);
            let alike = |o: &Claim| {
                [State::Live, State::Gone].contains(&o.state)
                    && o.days.is_some()
                    && o.days == c.days
                    && (o.names.is_empty() || c.names.is_empty() || share_a_name(&o.names, &c.names))
                    && opposite(o.total, c.total).or(opposite(o.paid, c.paid)) == Some(true)
            };
            let taken: Vec<usize> = (0..kept.len()).filter(|j| alike(&kept[*j])).collect();
            // one that is already withdrawn explains it: a live one beside it is the corrected claim
            if taken.iter().all(|j| kept[*j].state == State::Live) {
                let next = taken.into_iter().find(|j| !gone.contains(j));
                gone.extend(next);
            }
        }
        gone.extend(named);
    }
    kept.into_iter()
        .enumerate()
        .filter(|(i, c)| c.visit && c.state == State::Live && !gone.contains(i))
        .filter_map(|(_, c)| c.days.map(|d| (c, d)))
        .collect()
}

/// Make the services of two claims one, under the lower number.
fn join(service: &mut [usize], i: usize, j: usize) {
    let (from, to) = (service[i].max(service[j]), service[i].min(service[j]));
    for s in service.iter_mut().filter(|s| **s == from) {
        *s = to;
    }
}

/// One entry per service.
fn visits(claims: Vec<Claim>) -> Vec<Visit> {
    let claims = standing(claims);
    let all = &claims;
    // the claims are in order of their first day, so a later one overlaps when it starts in time
    let pairs: Vec<(usize, usize)> = (0..all.len())
        .flat_map(|i| {
            (i + 1..all.len())
                .take_while(move |j| all[*j].1.0 <= all[i].1.1)
                .map(move |j| (i, j))
        })
        .collect();
    let mut service: Vec<usize> = (0..all.len()).collect();
    // a clinician's claim during a hospital's is one service with it, unless it was at an office
    let inside = |a: &Claim, b: &Claim| a.institutional && !b.institutional && !b.office;
    for &(i, j) in &pairs {
        let (a, b) = (&all[i].0, &all[j].0);
        if share_a_name(&a.names, &b.names) || inside(a, b) || inside(b, a) {
            join(&mut service, i, j);
        }
    }
    // a claim that names nobody belongs to the first service of its days, before it is one of its own
    for both in [false, true] {
        for &(i, j) in &pairs {
            let nameless = [i, j].map(|k| all[k].0.names.is_empty());
            if service[i] == service[j] || !(nameless[0] || nameless[1]) || (nameless[0] && nameless[1]) != both {
                continue;
            }
            let alone = |k: usize| service.iter().filter(|s| **s == service[k]).count() == 1;
            if (nameless[0] && alone(i)) || (nameless[1] && alone(j)) {
                join(&mut service, i, j);
            }
        }
    }
    let mut out: BTreeMap<usize, Visit> = BTreeMap::new();
    for ((c, (start, end)), g) in claims.into_iter().zip(service) {
        let v = out.entry(g).or_insert_with(|| Visit {
            start,
            end,
            provider: None,
            names: Vec::new(),
            institutional: false,
            files: BTreeSet::new(),
        });
        v.start = v.start.min(start);
        v.end = v.end.max(end);
        // the hospital's own name before a clinician's
        if c.provider.is_some() && (v.provider.is_none() || (c.institutional && !v.institutional)) {
            v.provider = c.provider;
            v.institutional = c.institutional;
        }
        v.names.extend(c.names);
        v.files.insert(c.file);
    }
    out.into_values().collect()
}

// ---------------------------------------------------------- what is on file ----

/// The first and the last day an instant can have where it happened, in SQL: UTC-12 to UTC+14.
fn local_days_sql(first: &str, last: &str) -> String {
    format!(
        "(({first}) at time zone 'UTC' - interval '12 hours')::date, \
         (({last}) at time zone 'UTC' + interval '14 hours')::date"
    )
}

/// What the caller may read that could be the report of a visit. Its days are the ones an instant can
/// have ([`local_days_sql`]).
#[derive(Debug, Clone, Default)]
struct Filed {
    /// First day, last day, provider.
    visits: Vec<(NaiveDate, NaiveDate, Option<String>)>,
    documents: Vec<(NaiveDate, NaiveDate, Option<String>)>,
}

impl Filed {
    fn covers(&self, v: &Visit, window: Duration) -> bool {
        // None when either side names no provider
        let same = |p: &Option<String>| {
            p.as_ref()
                .filter(|_| !v.names.is_empty())
                .map(|p| v.names.iter().any(|n| same_provider(n, p)))
        };
        self.visits
            .iter()
            .any(|(a, b, p)| overlap((*a, *b), (v.start, v.end)) && same(p) != Some(false))
            || self.documents.iter().any(|(a, b, p)| {
                let last = match same(p) {
                    Some(true) => v.end + window,
                    Some(false) => return false,
                    None => v.end,
                };
                overlap((*a, *b), (v.start, last))
            })
    }
}

/// The open visits by first day: the files that show them, and the provider when they agree on one.
fn open(
    claims: Vec<Claim>,
    filed: &Filed,
    window: Duration,
    as_of: NaiveDate,
) -> BTreeMap<NaiveDate, (Option<String>, BTreeSet<Uuid>)> {
    let mut out: BTreeMap<NaiveDate, (Option<String>, BTreeSet<Uuid>)> = BTreeMap::new();
    for v in visits(claims) {
        // while the window is open the report may still come
        if v.end + window >= as_of || filed.covers(&v, window) {
            continue;
        }
        match out.get_mut(&v.start) {
            Some((provider, files)) => {
                if *provider != v.provider {
                    *provider = None;
                }
                files.extend(v.files);
            }
            None => {
                out.insert(v.start, (v.provider, v.files));
            }
        }
    }
    out
}

/// The visits and documents dated up to `as_of` that this caller may read. The pulls themselves are
/// no report.
async fn filed(conn: &mut PgConnection, perm: &Permission, as_of: NaiveDate) -> Result<Filed> {
    let pid = perm.profile.id;
    let visits: Vec<(NaiveDate, NaiveDate, Option<String>)> = sqlx::query_as(AssertSqlSafe(format!(
        "select {}, nullif(trim(e.provider_name), '') \
         from encounter e where e.profile_id = $1 and e.status = 'current' and e.superseded_at is null \
         and (cardinality(e.sensitivity) = 0 or $3) and coalesce(e.period_start, e.effective_at)::date <= $2",
        local_days_sql(
            "coalesce(e.period_start, e.effective_at)",
            "greatest(coalesce(e.period_start, e.effective_at), e.period_end)"
        )
    )))
    .bind(pid)
    .bind(as_of)
    .bind(perm.may_read_sensitive("read:records"))
    .fetch_all(&mut *conn)
    .await?;
    let taken = "coalesce(d.collected_at, d.reported_at)";
    let rows: Vec<(Uuid, NaiveDate, NaiveDate, Option<String>)> = sqlx::query_as(AssertSqlSafe(format!(
        "select d.id, {}, nullif(trim(d.provider_name), '') from document d \
         where d.profile_id = $1 and d.status = 'active' and coalesce(d.collected_at, d.reported_at)::date <= $2 \
         and {} and not exists (select from document_source s where s.document_id = d.id and s.channel = 'bluebutton')",
        local_days_sql(taken, taken),
        record_document_sql("d")
    )))
    .bind(pid)
    .bind(as_of)
    .fetch_all(&mut *conn)
    .await?;
    let ids: Vec<Uuid> = rows.iter().map(|r| r.0).collect();
    let readable = files_open(&mut *conn, perm, &ids).await?;
    Ok(Filed {
        visits,
        documents: rows
            .into_iter()
            .filter(|r| readable.contains(&r.0))
            .map(|(_, first, last, provider)| (first, last, provider))
            .collect(),
    })
}

// ------------------------------------------------------------- the prompts ----

/// The file of one pull.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Pull {
    pub document: Uuid,
    pub sha256: String,
}

/// The newest pull with the whole claims answer of each connection that has the prompts turned on, when
/// this caller may open its file. A pull whose claim search failed says nothing about the claims, so the
/// one before it counts, and an empty answer is an answer. Of two pulls that arrived together, the one
/// whose file was stored later counts. A connection that is switched off, one that moved to another
/// profile, and a newest pull that was removed give none.
pub async fn pulls(conn: &mut PgConnection, perm: &Permission) -> Result<Vec<Pull>> {
    let rows: Vec<Pull> = sqlx::query_as(
        "select distinct d.id as document, encode(d.blob_sha256, 'hex') as sha256 from source s \
         join lateral (select a.document_id from document_source a join document f on f.id = a.document_id \
           where a.source_id = s.id and a.channel = 'bluebutton' and a.source_ref = $2 \
           order by a.received_at desc, f.created_at desc, f.blob_sha256 limit 1) n on true \
         join document d on d.id = n.document_id \
         where s.profile_id = $1 and s.kind = 'bluebutton' and s.enabled \
         and s.config @> '{\"claim_prompts\":true}'::jsonb and d.profile_id = $1 and d.status = 'active' order by 1",
    )
    .bind(perm.profile.id)
    .bind(CLAIMS_ANSWERED)
    .fetch_all(&mut *conn)
    .await?;
    let ids: Vec<Uuid> = rows.iter().map(|r| r.document).collect();
    let readable = files_open(&mut *conn, perm, &ids).await?;
    Ok(rows.into_iter().filter(|r| readable.contains(&r.document)).collect())
}

/// The gap items of these claims, as `gaps::document` shapes its own. The claims come from files the
/// caller may open ([`pulls`]).
pub async fn items(
    conn: &mut PgConnection,
    perm: &Permission,
    claims: Vec<Claim>,
    as_of: NaiveDate,
) -> Result<Vec<Value>> {
    if claims.is_empty() {
        return Ok(Vec::new());
    }
    let g = gaps::load()?;
    let (source, cite) = g.row(RULE);
    let filed = filed(&mut *conn, perm, as_of).await?;
    Ok(open(claims, &filed, Duration::days(g.window_days), as_of)
        .into_iter()
        .map(|(day, (provider, files))| {
            let mut item = json!({
                "key": format!("claim:{}", iso(day)), "rule": RULE, "source": source, "cite": cite,
                "date": iso(day), "src": [], "documents": files,
            });
            if let (Some(m), Some(p)) = (item.as_object_mut(), provider) {
                m.insert("provider".into(), json!(p));
            }
            item
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(s: &str) -> NaiveDate {
        s.parse().expect("a test date")
    }

    fn kind(code: &str) -> Value {
        json!({"coding": [{"system": "http://terminology.hl7.org/CodeSystem/claim-type", "code": code}]})
    }

    fn total(value: f64) -> Value {
        json!([{"category": {"coding": [{"code": "submitted"}]}, "amount": {"value": value, "currency": "USD"}}])
    }

    /// A live office claim of North Clinic for 2025-11-10, with `changes` over it.
    fn eob(id: &str, changes: Value) -> Value {
        let mut e = json!({
            "resourceType": "ExplanationOfBenefit", "id": id, "meta": {"lastUpdated": "2025-12-01T00:00:00Z"},
            "status": "active", "type": kind("professional"), "use": "claim", "outcome": "complete",
            "billablePeriod": {"start": "2025-11-10", "end": "2025-11-10"},
            "provider": {"display": "North Clinic"},
            "diagnosis": [{"diagnosisCodeableConcept": {"coding": [{"code": "Z00.00", "display": "Example"}]}}],
            "procedure": [{"procedureCodeableConcept": {"coding": [{"code": "99213"}]}}],
            "total": total(120.5), "payment": {"amount": {"value": 80}},
        });
        for (k, v) in changes.as_object().into_iter().flatten() {
            e[k] = v.clone();
        }
        e
    }

    fn claims(eobs: &[Value]) -> Vec<Claim> {
        let entry: Vec<Value> = eobs
            .iter()
            .map(|e| json!({"fullUrl": "urn:x", "resource": e}))
            .collect();
        let bundle = json!({"resourceType": "Bundle", "type": "collection", "entry": entry}).to_string();
        read(bundle.as_bytes(), Uuid::nil()).expect("a bundle")
    }

    /// (day, provider) of each prompt on `as_of`.
    fn prompts_on(eobs: &[Value], filed: &Filed, as_of: &str) -> Vec<(String, Option<String>)> {
        open(claims(eobs), filed, Duration::days(30), date(as_of))
            .into_iter()
            .map(|(day, (provider, _))| (iso(day), provider))
            .collect()
    }

    fn prompts(eobs: &[Value]) -> Vec<(String, Option<String>)> {
        prompts_on(eobs, &Filed::default(), "2026-06-01")
    }

    fn one(day: &str, provider: &str) -> Vec<(String, Option<String>)> {
        vec![(day.into(), Some(provider.into()))]
    }

    #[test]
    fn an_unmatched_claim_is_one_prompt_and_keeps_no_code() {
        let live = eob("a", json!({}));
        assert_eq!(prompts(std::slice::from_ref(&live)), one("2025-11-10", "North Clinic"));
        let kept = format!("{:?}", claims(&[live]));
        assert!(kept.contains("North Clinic"), "{kept}");
        for code in ["Z00.00", "99213", "Example"] {
            assert!(!kept.contains(code), "{kept}");
        }
        let patient = json!({"resourceType": "Patient", "id": "p", "name": [{"family": "Rivera"}]});
        assert!(claims(&[patient]).is_empty());
        assert!(prompts(&[]).is_empty());
    }

    #[test]
    fn claims_for_one_service_are_one_prompt() {
        let same = [
            eob("a", json!({})),
            eob("a", json!({})),
            eob("b", json!({"provider": {"display": "NORTH CLINIC"}})),
            eob("c", json!({"provider": {}})),
        ];
        // two spellings of one name: the order of the pull does not choose the one shown
        for mut n in 0..24 {
            let mut left = same.to_vec();
            let mut order = Vec::new();
            for k in (1..=left.len()).rev() {
                order.push(left.remove(n % k));
                n /= k;
            }
            assert_eq!(prompts(&order), one("2025-11-10", "NORTH CLINIC"), "{order:?}");
        }

        let stay = eob(
            "h",
            json!({"type": kind("institutional"), "provider": {"display": "Hospital Norte"},
                   "billablePeriod": {"start": "2025-11-08", "end": "2025-11-12"}}),
        );
        let clinician = |place: &str| {
            let place = json!({"coding": [{"system": "https://www.cms.gov/place-of-service", "code": place}]});
            eob(
                "d",
                json!({"provider": {"display": "Vega"}, "item": [{"locationCodeableConcept": place}]}),
            )
        };
        assert_eq!(
            prompts(&[clinician("21"), stay.clone()]),
            one("2025-11-08", "Hospital Norte")
        );
        // an office visit during the stay is another one
        assert_eq!(prompts(&[clinician("11"), stay]).len(), 2);

        // two services on one day share its prompt, which then names neither
        let two = [eob("a", json!({})), eob("b", json!({"provider": {"display": "Vega"}}))];
        assert_eq!(prompts(&two), [("2025-11-10".to_string(), None)]);
    }

    #[test]
    fn a_withdrawn_claim_is_no_prompt() {
        let refused = json!([{"category": {"coding": [{"code": "denialreason"}]}}]);
        let payment = |code: &str| {
            let system = "http://hl7.org/fhir/us/carin-bb/CodeSystem/C4BBPayerClaimPaymentStatusCode";
            json!({"type": {"coding": [{"system": system, "code": code}]}})
        };
        let gone = [
            json!({"status": "cancelled"}),
            json!({"status": "entered-in-error"}),
            json!({"status": "draft"}),
            json!({"use": "preauthorization"}),
            json!({"outcome": "error"}),
            json!({"disposition": "Claim denied."}),
            json!({"disposition": "Claim denied. Do not bill the patient."}),
            json!({"disposition": "Denied: service not covered"}),
            json!({"disposition": "Service not covered, claim denied"}),
            json!({"disposition": "Denied, no partial payment"}),
            json!({"disposition": "Denied in full"}),
            json!({"disposition": "Claim denied in Part B"}),
            json!({"disposition": "Claim denied (not covered)"}),
            json!({"disposition": "Claim denied (partially covered service)"}),
            json!({"disposition": "Claim denied (in Part B)"}),
            json!({"disposition": "Denied: not all services are covered"}),
            json!({"disposition": "Not all records were received and the claim was denied"}),
            json!({"disposition": "Some records were missing and the claim was denied"}),
            json!({"disposition": "Denied: some services are not covered"}),
            json!({"disposition": "Some or all services were denied"}),
            json!({"disposition": "Several records were missing and the claim was denied"}),
            json!({"disposition": "Most recent claim denied"}),
            json!({"disposition": "Every one of the services was denied"}),
            json!({"disposition": "Claim denied for some reason"}),
            json!({"disposition": "Claim denied for several reasons."}),
            json!({"disposition": "Claim denied for some reason only"}),
            json!({"disposition": "Claim denied for all services"}),
            json!({"disposition": "Claim denied for some services not covered"}),
            json!({"payment": payment("denied")}),
            json!({"payment": payment("denied"), "disposition": "Partially denied"}),
            json!({"payment": payment("another"), "disposition": "Claim denied."}),
            json!({"payment": payment("paid"), "status": "cancelled"}),
            // the controls of the two paid claims with a denial reason below
            json!({"adjudication": refused}),
            json!({"item": [{"adjudication": refused}, {"adjudication": refused}]}),
            json!({"total": total(-120.5)}),
            json!({"total": [], "payment": {"amount": {"value": -80}}}),
            json!({"total": total(0.0), "payment": {"amount": {"value": -80}}}),
            json!({"related": [{"relationship": {"coding": [{"code": "replacedby"}]}}]}),
        ];
        for changes in gone {
            assert!(prompts(&[eob("a", changes.clone())]).is_empty(), "{changes}");
        }
        // the controls: still a visit
        let live = [
            json!({"use": null}),
            json!({"outcome": "partial"}),
            json!({"disposition": "Partially denied"}),
            json!({"disposition": "Claim denied partially"}),
            json!({"disposition": "Denied in part"}),
            json!({"disposition": "Claim denied in part"}),
            json!({"disposition": "Partly denied"}),
            json!({"disposition": "Claim denied partly"}),
            json!({"disposition": "Claim denied (partially)"}),
            json!({"disposition": "Claim denied (in part)."}),
            json!({"disposition": "Claim (partially) denied"}),
            json!({"disposition": "Not all services were denied"}),
            json!({"disposition": "Not all of the claim lines have been denied."}),
            json!({"disposition": "Not every service was denied"}),
            json!({"disposition": "Some services were denied"}),
            json!({"disposition": "Some of the claim lines have been denied."}),
            json!({"disposition": "Several services were denied"}),
            json!({"disposition": "Many of the charges were denied"}),
            json!({"disposition": "Most services have been denied."}),
            json!({"disposition": "Claim denied for some services"}),
            json!({"disposition": "Claim denied for some services only"}),
            json!({"disposition": "Denied for several of the claim lines."}),
            json!({"disposition": "Not denied"}),
            json!({"disposition": "Not completely denied"}),
            json!({"disposition": "Not entirely denied"}),
            json!({"disposition": "The claim has not yet been denied or rejected."}),
            json!({"payment": payment("paid")}),
            json!({"payment": payment("partiallypaid")}),
            json!({"payment": payment("paid"), "disposition": "Paid; line 2 denied"}),
            json!({"payment": payment("partiallypaid"), "disposition": "Partially paid, 1 line denied"}),
            json!({"payment": payment("partiallypaid"), "adjudication": refused}),
            json!({"payment": payment("paid"), "item": [{"adjudication": refused}, {"adjudication": refused}]}),
            json!({"item": [{"adjudication": refused}, {"adjudication": []}]}),
            // a deductible above the payment, not a reversal
            json!({"payment": {"amount": {"value": -80}}}),
            // nothing submitted and nothing paid takes nothing back
            json!({"total": total(0.0), "payment": {"amount": {"value": 0}}}),
        ];
        for changes in live {
            assert_eq!(prompts(&[eob("a", changes.clone())]).len(), 1, "{changes}");
        }
    }

    /// A search back to the start for each "denied" takes far longer: 3,200 million steps for each text.
    /// The limit is wide because a busy runner can hold one pass up for seconds.
    #[test]
    fn a_long_row_of_denials_is_read_in_one_pass() {
        let said = "denied ".repeat(80_000);
        let start = std::time::Instant::now();
        assert!(says_denied(&said));
        assert!(!says_denied(&format!("not {said}")));
        let took = start.elapsed();
        assert!(took < std::time::Duration::from_secs(15), "{took:?}");
    }

    #[test]
    fn a_later_claim_takes_an_earlier_one_back() {
        let a = eob("a", json!({}));
        let prior = json!([{"relationship": {"coding": [{"code": "prior"}]}, "claim": {"reference": "ExplanationOfBenefit/a"}}]);
        let later = json!({"lastUpdated": "2025-12-20T00:00:00Z"});
        for (what, other) in [
            (
                "a newer version in error",
                eob("a", json!({"meta": later, "status": "entered-in-error"})),
            ),
            (
                "a newer cancelled version",
                eob("a", json!({"meta": later, "status": "cancelled"})),
            ),
            ("a cancelled copy as new", eob("a", json!({"status": "cancelled"}))),
            (
                "a reversal that names it",
                eob("r", json!({"related": prior, "total": total(-120.5)})),
            ),
            (
                "a reversal that names nothing",
                eob("r", json!({"total": total(-120.5)})),
            ),
            (
                "a reversal of the payment alone",
                eob("r", json!({"total": total(0.0), "payment": {"amount": {"value": -80}}})),
            ),
        ] {
            for eobs in [[a.clone(), other.clone()], [other, a.clone()]] {
                assert!(prompts(&eobs).is_empty(), "{what}");
            }
        }
        // the controls: another amount, an older version, and a draft that replaces nothing yet
        for (what, other) in [
            ("another amount", eob("r", json!({"total": total(-20.0)}))),
            (
                "another payment",
                eob("r", json!({"total": total(0.0), "payment": {"amount": {"value": -20}}})),
            ),
            (
                "an older version",
                eob(
                    "a",
                    json!({"meta": {"lastUpdated": "2025-11-20T00:00:00Z"}, "status": "cancelled"}),
                ),
            ),
            ("a draft", eob("n", json!({"related": prior, "status": "draft"}))),
        ] {
            assert_eq!(prompts(&[a.clone(), other]).len(), 1, "{what}");
        }
        // a replacement stands in its place
        let days = json!({"start": "2025-11-11", "end": "2025-11-11"});
        let new = eob("n", json!({"related": prior, "billablePeriod": days}));
        assert_eq!(prompts(&[a, new]), one("2025-11-11", "North Clinic"));
        // a corrected claim outlives the reversal of the one it corrects
        let corrected = [
            eob("a", json!({"status": "cancelled"})),
            eob("r", json!({"total": total(-120.5)})),
            eob("n", json!({})),
        ];
        assert_eq!(prompts(&corrected).len(), 1);
    }

    #[test]
    fn a_payment_of_zero_does_not_pick_the_claim_a_reversal_takes_back() {
        let pair = |paid: i64| {
            [
                eob("a", json!({"total": [], "payment": {"amount": {"value": paid}}})),
                eob(
                    "r",
                    json!({"total": total(-150.0), "payment": {"amount": {"value": -paid}}}),
                ),
            ]
        };
        // all of it on the deductible, beside the reversal of another claim
        assert_eq!(prompts(&pair(0)), one("2025-11-10", "North Clinic"));
        // the control: the opposite payment does pick it
        assert!(prompts(&pair(40)).is_empty());
    }

    #[test]
    fn pharmacy_equipment_and_laboratory_claims_are_no_visit() {
        let cms = |system: &str, code: &str| {
            let system = format!("https://bluebutton.cms.gov/resources/{system}");
            json!({"type": {"coding": [
                {"system": system, "code": code},
                {"system": "http://terminology.hl7.org/CodeSystem/claim-type", "code": "professional"}]}})
        };
        let place = |code: &str| {
            let place = json!({"coding": [{"system": "https://bluebutton.cms.gov/resources/variables/line_place_of_srvc_cd",
                                           "code": code}]});
            json!({"item": [{"locationCodeableConcept": place}]})
        };
        for changes in [
            json!({"type": kind("pharmacy")}),
            json!({"type": {"text": "Something else"}}),
            cms("codesystem/eob-type", "PDE"),
            cms("codesystem/eob-type", "DME"),
            cms("variables/nch_clm_type_cd", "82"),
            place("81"),
        ] {
            assert!(prompts(&[eob("a", changes.clone())]).is_empty(), "{changes}");
        }
        for changes in [
            json!({"type": kind("oral")}),
            cms("codesystem/eob-type", "CARRIER"),
            cms("variables/nch_clm_type_cd", "71"),
            place("11"),
        ] {
            assert_eq!(prompts(&[eob("a", changes.clone())]).len(), 1, "{changes}");
        }
    }

    #[test]
    fn the_days_come_from_the_period_or_the_lines() {
        let days =
            |changes: Value| -> Vec<String> { prompts(&[eob("a", changes)]).into_iter().map(|(day, _)| day).collect() };
        assert_eq!(
            days(json!({"billablePeriod": {"start": "2025-11-10T23:30:00-05:00"}})),
            ["2025-11-10"]
        );
        assert_eq!(
            days(json!({"billablePeriod": {"start": "2025-11-10", "end": "2025-01-01"}})),
            ["2025-11-10"]
        );
        let lines = json!([{"servicedPeriod": {"start": "2025-11-12"}}, {"servicedDate": "2025-11-11"}]);
        assert_eq!(days(json!({"billablePeriod": null, "item": lines})), ["2025-11-11"]);
        for unknown in [json!(null), json!({"start": "2025-11"}), json!({"end": "2025-11-10"})] {
            assert!(days(json!({"billablePeriod": unknown.clone()})).is_empty(), "{unknown}");
        }
        // the 30 days after the last day come first
        let stay = [eob(
            "a",
            json!({"billablePeriod": {"start": "2025-11-08", "end": "2025-11-10"}}),
        )];
        assert!(prompts_on(&stay, &Filed::default(), "2025-12-10").is_empty());
        assert_eq!(prompts_on(&stay, &Filed::default(), "2025-12-11").len(), 1);
    }

    #[test]
    fn a_visit_or_a_document_on_file_clears_it() {
        let named = [eob("a", json!({}))];
        let nameless = [eob("a", json!({"provider": null}))];
        let who = |p: &str| (!p.is_empty()).then(|| p.to_string());
        let visit = |a: &str, b: &str, p: &str| Filed {
            visits: vec![(date(a), date(b), who(p))],
            ..Filed::default()
        };
        let document = |d: &str, p: &str| Filed {
            documents: vec![(date(d), date(d), who(p))],
            ..Filed::default()
        };
        let left = |eobs: &[Value], filed: Filed| prompts_on(eobs, &filed, "2026-06-01").len();
        for (what, filed, of_named, of_nameless) in [
            ("the visit", visit("2025-11-10", "2025-11-10", "north clinic"), 0, 0),
            ("a visit around it", visit("2025-11-09", "2025-11-11", ""), 0, 0),
            (
                "another provider's visit",
                visit("2025-11-10", "2025-11-10", "Vega"),
                1,
                0,
            ),
            ("a visit the day before", visit("2025-11-09", "2025-11-09", ""), 1, 1),
            ("its report", document("2025-11-10", "North Clinic"), 0, 0),
            (
                "its report, 30 days later",
                document("2025-12-10", "North Clinic"),
                0,
                1,
            ),
            (
                "its report, 31 days later",
                document("2025-12-11", "North Clinic"),
                1,
                1,
            ),
            ("a document of that day", document("2025-11-10", ""), 0, 0),
            ("a later document of nobody", document("2025-11-20", ""), 1, 1),
            ("another provider's document", document("2025-11-10", "Vega"), 1, 0),
            ("an earlier document", document("2025-11-09", "North Clinic"), 1, 1),
        ] {
            assert_eq!(left(&named, filed.clone()), of_named, "{what}");
            assert_eq!(left(&nameless, filed), of_nameless, "{what}, no provider on the claim");
        }
    }

    #[test]
    fn a_provider_is_named_by_its_reference_and_a_referrer_is_not_one() {
        let changes = json!({
            "contained": [{"resourceType": "Organization", "id": "org", "name": "  North \n Clinic "},
                          {"resourceType": "Practitioner", "id": "doc", "name": [{"given": ["Ana"], "family": "Vega"}]}],
            "provider": {"reference": "#org"},
            "careTeam": [{"provider": {"reference": "#doc"}},
                         {"provider": {"display": "Soto"}, "role": {"coding": [{"code": "referring"}]}}],
        });
        let read = claims(&[eob("a", changes)]);
        assert_eq!(read[0].provider.as_deref(), Some("North Clinic"));
        assert_eq!(read[0].names, ["Ana Vega", "North Clinic"]);
        let long = eob("a", json!({"provider": {"display": "x".repeat(500)}}));
        assert_eq!(claims(&[long])[0].provider.as_ref().map(String::len), Some(NAME_MAX));
    }

    #[test]
    fn a_file_that_does_not_read_is_an_error_and_an_empty_one_is_not() {
        assert!(read(&b"{\"entry\": [{\"resource\": "[..], Uuid::nil()).is_err());
        assert!(read(&b"{\"entry\": 3}"[..], Uuid::nil()).is_err());
        assert!(read(&b"{}"[..], Uuid::nil()).is_ok_and(|c| c.is_empty()));
    }
}
