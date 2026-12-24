//! The "Health at a glance" page (`state/glance.py`): one card per body system, the medication strip
//! with PGx badges, changes since the last draw, gaps, genome highlights and the state hash. Display
//! data derived from the same evaluation as the hashed body; status words come only from the engine.
//! Shape: `Dashboard` in ui/src/lib/api/types.ts.

use std::collections::{BTreeSet, HashMap};

use chrono::{SubsecRound, Utc};
use ownhealth_core::access::Scopes;
use ownhealth_core::{Result, langs};
use ownhealth_genome::{hla_call, hla_negatives, hla_positives};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::drugs::{conflict_text, hla_markers};
use crate::engine::{Evaluation, Marker, casefold, iso, med_drug, parse_date, str_of};
use crate::num::{self, num, to_f64};
use crate::pack::{P, Pack, cpic_snapshot, int, text, truthy};

/// A country's name per language: (code, its name in each registry language).
const COUNTRIES: &[(&str, &[(&str, &str)])] = &[
    (
        "ES",
        &[
            ("es", "España"),
            ("en", "Spain"),
            ("de", "Spanien"),
            ("fr", "Espagne"),
            ("ca", "Espanya"),
            ("it", "Spagna"),
            ("pt", "Espanha"),
        ],
    ),
    (
        "PT",
        &[
            ("es", "Portugal"),
            ("en", "Portugal"),
            ("de", "Portugal"),
            ("fr", "Portugal"),
            ("ca", "Portugal"),
            ("it", "Portogallo"),
            ("pt", "Portugal"),
        ],
    ),
    (
        "FR",
        &[
            ("es", "Francia"),
            ("en", "France"),
            ("de", "Frankreich"),
            ("fr", "France"),
            ("ca", "França"),
            ("it", "Francia"),
            ("pt", "França"),
        ],
    ),
    (
        "DE",
        &[
            ("es", "Alemania"),
            ("en", "Germany"),
            ("de", "Deutschland"),
            ("fr", "Allemagne"),
            ("ca", "Alemanya"),
            ("it", "Germania"),
            ("pt", "Alemanha"),
        ],
    ),
    (
        "IT",
        &[
            ("es", "Italia"),
            ("en", "Italy"),
            ("de", "Italien"),
            ("fr", "Italie"),
            ("ca", "Itàlia"),
            ("it", "Italia"),
            ("pt", "Itália"),
        ],
    ),
    (
        "GB",
        &[
            ("es", "Reino Unido"),
            ("en", "United Kingdom"),
            ("de", "Vereinigtes Königreich"),
            ("fr", "Royaume-Uni"),
            ("ca", "Regne Unit"),
            ("it", "Regno Unito"),
            ("pt", "Reino Unido"),
        ],
    ),
    (
        "US",
        &[
            ("es", "Estados Unidos"),
            ("en", "United States"),
            ("de", "Vereinigte Staaten"),
            ("fr", "États-Unis"),
            ("ca", "Estats Units"),
            ("it", "Stati Uniti"),
            ("pt", "Estados Unidos"),
        ],
    ),
];

/// The registry languages a country name lacks.
pub fn missing_langs(langs: &[&str]) -> Vec<String> {
    COUNTRIES
        .iter()
        .flat_map(|(code, names)| {
            langs::missing(&langs::codes(names), langs)
                .into_iter()
                .map(move |l| format!("country {code} has no `{l}` name"))
        })
        .collect()
}

const NORMAL_PHENOTYPES: [&str; 4] = ["normal metabolizer", "normal function", "indeterminate", "no result"];

fn f(v: Option<Decimal>) -> Value {
    v.map_or(Value::Null, |d| json!(to_f64(&d)))
}

pub fn actionable_phenotype(phenotype: Option<&str>) -> bool {
    let p = casefold(phenotype.unwrap_or_default().trim());
    !p.is_empty() && !NORMAL_PHENOTYPES.contains(&p.as_str()) && !p.ends_with("negative")
}

/// The one badge of a medicine: its results side by side, each with its own line of text. `gene`, `phenotype`, `level`
/// and `src` are those of the first; `srcs` names every file behind the badge, when there is more than one.
fn one_badge(results: Vec<Value>) -> Value {
    let joined = |key: &str, by: &str| {
        let texts: Vec<&str> = results.iter().filter_map(|r| r[key].as_str()).collect();
        texts.join(by)
    };
    let (label, text) = (joined("label", " · "), joined("text", "\n"));
    let mut srcs: Vec<Value> = Vec::new();
    for src in results.iter().flat_map(|r| r["srcs"].as_array().into_iter().flatten()) {
        if !srcs.contains(src) {
            srcs.push(src.clone());
        }
    }
    let Some(Value::Object(mut badge)) = results.into_iter().next() else {
        return Value::Null;
    };
    badge.insert("label".into(), json!(label));
    badge.insert("text".into(), json!(text));
    if srcs.len() > 1 {
        badge.insert("srcs".into(), json!(srcs));
    } else {
        badge.shift_remove("srcs");
    }
    Value::Object(badge)
}

fn value_of(m: &Marker, spec: &Map<String, Value>, lang: &str) -> (String, String) {
    if m.source == "wearables" {
        let unit = spec.get("unit").map(text).unwrap_or_default();
        let Some(v) = m.wearable.as_ref().and_then(|w| w.value) else {
            return (String::new(), unit);
        };
        let whole = v.trunc().to_i64().unwrap_or(0);
        if spec.get("format").and_then(Value::as_str) == Some("hm") {
            return (format!("{}:{:02}", whole.div_euclid(60), whole.rem_euclid(60)), unit);
        }
        if spec.get("agg").and_then(Value::as_str) == Some("sum30") {
            return (num::count(whole, lang), unit);
        }
        return (num::localized(&num(&v), lang), unit);
    }
    match m.latest() {
        Some(p) => (num::localized(&p.shown(), lang), p.unit.clone().unwrap_or_default()),
        None => (String::new(), String::new()),
    }
}

/// The reference band in the spark's (canonical) unit; the range is printed in the report's unit.
fn band(m: &Marker) -> Value {
    let Some(p) = m.latest() else { return Value::Null };
    if p.ref_low.is_none() && p.ref_high.is_none() {
        return Value::Null;
    }
    let (mut low, mut high) = (p.ref_low, p.ref_high);
    if let (Some(_), Some(from), Some(to)) = (p.canonical, p.unit_ucum.as_deref(), p.canonical_unit.as_deref())
        && !from.is_empty()
        && !to.is_empty()
        && from != to
    {
        let conv = |b: Option<Decimal>| -> std::result::Result<Option<Decimal>, ()> {
            match b {
                None => Ok(None),
                Some(b) => match ownhealth_normalize::convert(b, from, to, &m.key) {
                    Ok(Some(c)) => Ok(Some(c)),
                    _ => Err(()),
                },
            }
        };
        match (conv(low), conv(high)) {
            (Ok(l), Ok(h)) => (low, high) = (l, h),
            _ => return Value::Null,
        }
    }
    let low = low.unwrap_or(Decimal::ZERO);
    let high = match high {
        Some(h) => h,
        None => {
            let base = low.checked_mul(num::parse("1.33").unwrap_or_default()).unwrap_or(low);
            let unit = p.comparable_unit();
            m.points
                .iter()
                .filter(|x| x.comparable_unit() == unit)
                .filter_map(|x| x.comparable())
                .fold(base, Decimal::max)
        }
    };
    json!([to_f64(&low), to_f64(&high)])
}

/// What a marker row shows of the world around it: wearable source names, and source labels as the
/// reader may see them ([`ownhealth_core::issuer::src_labels`]).
struct Around<'a> {
    sources: &'a HashMap<i16, String>,
    labels: &'a HashMap<String, Option<String>>,
}

fn marker_row(m: &Marker, spec: &Map<String, Value>, pack: &Pack, lang: &str, around: &Around<'_>) -> Value {
    let sources = around.sources;
    let (value, unit) = value_of(m, spec, lang);
    if m.source == "wearables" {
        let Some(w) = &m.wearable else { return Value::Null };
        let name = langs::lookup(lang, |l| spec.get(l).filter(|v| truthy(v))).map_or_else(|| m.key.clone(), text);
        let newest = iso(w.newest);
        let label = [
            sources.get(&w.source).map(String::as_str),
            Some(newest.as_str()),
            Some("30 d"),
        ]
        .into_iter()
        .flatten()
        .filter(|x| !x.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
        return json!({
            "alias_group": m.key,
            "name": name,
            "value": value,
            "unit": unit,
            "status": m.status,
            "stale": m.stale,
            "date": newest,
            "src": null,
            "src_label": label,
            "spark": w.spark.iter().map(|x| f(*x)).collect::<Vec<_>>(),
            "band": null,
            "rule": m.rule,
        });
    }
    let Some(p) = m.latest() else { return Value::Null };
    let spark_n = usize::try_from(int(pack.dashboard.get("spark_points")).unwrap_or(9)).unwrap_or(9);
    // every point in the newest one's unit; one in an equivalent notation (10^3/µL, 10^9/L) is
    // converted, the way get_trend draws it, and one that does not convert is left out
    let spark_unit = p.comparable_unit();
    let points: Vec<Option<Decimal>> = m
        .points
        .iter()
        .filter_map(|x| {
            let v = x.comparable()?;
            let u = x.comparable_unit();
            if u == spark_unit {
                return Some(Some(v));
            }
            let (from, to) = (u.filter(|s| !s.is_empty())?, spark_unit.filter(|s| !s.is_empty())?);
            ownhealth_normalize::convert(v, from, to, &m.key)
                .ok()
                .flatten()
                .map(Some)
        })
        .collect();
    let points = &points[points.len().saturating_sub(spark_n)..];
    let mut row = json!({
        "alias_group": m.key,
        "name": pack.name(&m.key, lang),
        "value": value,
        "unit": unit,
        "status": m.status,
        "stale": m.stale,
        "date": iso(p.date),
        "src": p.src,
        "src_label": around.labels.get(&p.src).cloned().flatten(),
        "spark": points.iter().map(|x| f(*x)).collect::<Vec<_>>(),
        "band": band(m),
        "rule": m.rule,
    });
    if p.assumed_not_pregnant {
        row["assumptions"] = json!(["not_pregnant"]);
    }
    row
}

/// Source id -> its label (device, else provider), for the wearable cards' provenance.
async fn wearable_sources(conn: &mut PgConnection, profile_id: Uuid) -> Result<HashMap<i16, String>> {
    let rows: Vec<(i16, Option<String>)> =
        sqlx::query_as("select id, coalesce(device, provider) from wearable_source where profile_id = $1")
            .bind(profile_id)
            .fetch_all(conn)
            .await?;
    Ok(rows.into_iter().filter_map(|(id, s)| s.map(|s| (id, s))).collect())
}

/// The page data without `review_open`: which review items count depends on the reader's grant, not on
/// read scopes, so the API adds that count.
pub async fn build_dashboard(
    conn: &mut PgConnection,
    ev: &Evaluation,
    body: &Value,
    pack: &Pack,
    lang: &str,
    scopes: &Scopes,
) -> Result<Value> {
    let lang = ownhealth_core::langs::lang_or_default(lang);
    let as_of = ev.as_of;
    let max_markers = usize::try_from(int(pack.dashboard.get("max_markers_per_card")).unwrap_or(3)).unwrap_or(3);
    let labs_ok = scopes.contains("read:labs");
    let wear_ok = scopes.contains("read:wearables");
    let sources = if wear_ok {
        wearable_sources(&mut *conn, ev.profile_id).await?
    } else {
        HashMap::new()
    };
    let empty = Map::new();
    let shown_srcs: Vec<String> = if labs_ok {
        ev.markers
            .iter()
            .filter_map(Marker::latest)
            .map(|p| p.src.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    } else {
        Vec::new()
    };
    let labels = ownhealth_core::issuer::src_labels(&mut *conn, scopes, &shown_srcs).await?;
    let around = Around {
        sources: &sources,
        labels: &labels,
    };

    let mut systems = Vec::new();
    for (s, def) in ev.systems.iter().zip(&pack.systems) {
        let allowed = if def.source == "labs" { labs_ok } else { wear_ok };
        let mut rows = Vec::new();
        if allowed {
            // Assessed markers take the card's slots first; an unassessed reading (a lone or censored
            // value, `nodata` with a value) fills only the slots left, so it never hides an assessed
            // result the card's status counts. The rows keep the pack's marker order.
            let measured: Vec<(usize, &Value, &Marker)> = def
                .markers
                .iter()
                .zip(&s.markers)
                .enumerate()
                .map(|(pos, (spec, &mi))| (pos, spec, &ev.markers[mi]))
                .filter(|(_, _, m)| m.has_data())
                .collect();
            let mut chosen: Vec<&(usize, &Value, &Marker)> = measured
                .iter()
                .filter(|(_, _, m)| m.status != "nodata")
                .chain(measured.iter().filter(|(_, _, m)| m.status == "nodata"))
                .take(max_markers)
                .collect();
            chosen.sort_by_key(|(pos, _, _)| *pos);
            for (_, spec, m) in chosen {
                rows.push(marker_row(m, spec.as_object().unwrap_or(&empty), pack, lang, &around));
            }
        }
        let name = langs::lookup(lang, |l| def.names.get(l).filter(|v| truthy(v))).map_or_else(|| s.key.clone(), text);
        let mut card = Map::new();
        card.insert("key".into(), json!(s.key));
        card.insert("name".into(), json!(name));
        card.insert("status".into(), json!(if allowed { s.status } else { "nodata" }));
        card.insert("markers".into(), Value::Array(rows));
        card.insert(
            "newest".into(),
            match s.newest {
                Some(d) if allowed => json!(iso(d)),
                _ => Value::Null,
            },
        );
        card.insert("rule".into(), json!(if allowed { &s.rule } else { &def.file }));
        card.insert("rule_file".into(), json!(def.file));
        card.insert("withheld".into(), json!(!allowed));
        if !allowed {
            card.insert(
                "needs".into(),
                json!(if def.source == "labs" {
                    "read:labs"
                } else {
                    "read:wearables"
                }),
            );
        }
        systems.push(Value::Object(card));
    }

    // changes since the previous draw, among the lab markers on the page
    let lab_markers: Vec<&Marker> = ev
        .markers
        .iter()
        .filter(|m| m.source == "labs" && !m.points.is_empty())
        .collect();
    // A draw is a day with a lab report. A value typed by hand is not one, so it never hides the
    // changes between the last two reports; with only hand-typed values, those days count.
    let reported = lab_markers
        .iter()
        .any(|m| m.points.iter().any(|p| p.src_kind != "manual"));
    let draws: BTreeSet<_> = lab_markers
        .iter()
        .flat_map(|m| {
            m.points
                .iter()
                .filter(|p| !reported || p.src_kind != "manual")
                .map(|p| p.date)
        })
        .collect();
    let mut draws: Vec<_> = draws.into_iter().collect();
    draws.reverse();
    let latest_draw = draws.first().copied();
    let prev_draw = draws.get(1).copied();
    let mut changes = Vec::new();
    let mut not_this_time = Vec::new();
    if labs_ok && let Some(latest_draw) = latest_draw {
        let min_pct = pack
            .dashboard
            .get("changes_min_pct")
            .and_then(|v| num::parse(&text(v)))
            .unwrap_or(Decimal::from(15));
        for m in &lab_markers {
            let Some(p) = m.latest() else { continue };
            if p.date != latest_draw {
                if m.stale {
                    not_this_time.push(json!(pack.name(&m.key, lang)));
                }
                continue;
            }
            let prev: Vec<_> = m.points[..m.points.len() - 1]
                .iter()
                .filter(|x| x.comparable().is_some() && x.comparable_unit() == p.comparable_unit())
                .collect();
            let (Some(last_prev), Some(b)) = (prev.last(), p.comparable()) else {
                continue;
            };
            let Some(a) = last_prev.comparable().filter(|a| !a.is_zero()) else {
                continue;
            };
            let pct = (b - a).checked_div(a).and_then(|x| x.checked_mul(Decimal::from(100)));
            let Some(pct) = pct else { continue };
            if matches!(m.status, "out" | "watch") || pct.abs() >= min_pct {
                changes.push(json!({
                    "name": pack.name(&m.key, lang),
                    "from": last_prev.shown(),
                    "to": p.shown(),
                    "unit": p.unit.clone().unwrap_or_default(),
                    "direction": if b > a { "up" } else { "down" },
                    "status": m.status,
                    "src": p.src,
                }));
            }
        }
    }

    // gaps: stale series (grouped by the rule that set them) and never-measured analytes
    let mut due = Vec::new();
    if labs_ok {
        let mut by_rule: Vec<(String, Vec<&Map<String, Value>>)> = Vec::new();
        for st in body
            .get("stale")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
        {
            let rule = st.get("rule").map(text).unwrap_or_default();
            match by_rule.iter_mut().find(|(r, _)| *r == rule) {
                Some((_, items)) => items.push(st),
                None => by_rule.push((rule, vec![st])),
            }
        }
        for (rule, items) in by_rule {
            let names = items
                .iter()
                .map(|i| pack.name(str_of(i, "group").unwrap_or_default(), lang))
                .collect::<Vec<_>>()
                .join(" + ");
            due.push(json!({
                "title": pack.text("due.retest", lang, &[("name", P::from(names))])?,
                "why": crate::rendering::due_why(pack, &rule, false, lang)?,
                "status": "stale",
                "kind": "lab",
                "phase": null,
                "rule": rule,
            }));
        }
        for n in body
            .get("never_measured")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
        {
            let rule = n.get("rule").map(text).unwrap_or_default();
            due.push(json!({
                "title": pack.name(str_of(n, "group").unwrap_or_default(), lang),
                "why": crate::rendering::due_why(pack, &rule, true, lang)?,
                "status": "watch",
                "kind": "lab",
                "phase": null,
                "rule": rule,
            }));
        }
    }

    // screenings, vaccines and the lab gaps above as one list with stable keys (ownhealth.prevention/v1);
    // the Due card shows these and keeps a `due` row only when no item here has its rule
    // `prevention_withheld` names the scopes the card lacks, so an empty card is not read as nothing due
    let (prevention_due, prevention_withheld) = if scopes.contains("read:records") {
        let doc = crate::prevention::from_evaluation(&mut *conn, ev, body, pack).await?;
        let mut shown = crate::prevention::render(&doc, pack, lang, scopes)?;
        (shown["items"].take(), shown["withheld_scopes"].take())
    } else {
        (json!([]), json!(["read:records"]))
    };

    // medication strip with PGx badges (CPIC level A pairs with a non-normal phenotype)
    let genome_ok = scopes.contains("read:genome");
    let on_file = if genome_ok { &ev.findings[..] } else { &[] };
    let findings: Vec<_> = on_file.iter().filter(|f| !f.unread()).collect();
    let hla_rows = if genome_ok { &ev.hla_rows[..] } else { &[] };
    let snap = cpic_snapshot()?;
    let pairs: Vec<&Map<String, Value>> = snap
        .get("pairs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .collect();
    let mut medications = Vec::new();
    if scopes.contains("read:records") {
        for med in &ev.medications {
            let key = med_drug(pack, med);
            // every positive HLA marker of the medicine, then the first other gene with an actionable result
            let mut markers: Vec<Value> = Vec::new();
            let mut other: Option<Value> = None;
            for pair in pairs
                .iter()
                .filter(|p| key.is_some() && str_of(p, "drugname") == key.as_deref())
            {
                let gene = str_of(pair, "genesymbol");
                let level = pair.get("cpiclevel").map(text).unwrap_or_default();
                // an HLA gene has a result for each marker: the ones CPIC ties to this medicine decide, as in the
                // drug check
                if let Some(gene) = gene.filter(|g| g.starts_with("HLA-")) {
                    let tied = str_of(pair, "drugid").and_then(|id| hla_markers(snap, id).remove(gene));
                    for marker in tied.into_iter().flatten() {
                        let call = hla_call(hla_rows, gene, &marker);
                        let Some(row) = call.row.filter(|_| call.positive) else {
                            continue;
                        };
                        let mut badge_text = pack.text(
                            "pgx.badge",
                            lang,
                            &[
                                ("gene", P::from(&marker)),
                                ("phenotype", P::from(crate::phenotype::words("positive", lang))),
                                ("level", P::from(level.clone())),
                            ],
                        )?;
                        let mut srcs = vec![&row["src"]];
                        if call.negative {
                            badge_text = format!("{badge_text}. {}", conflict_text(&marker, lang)?);
                            srcs.extend(hla_negatives(hla_rows, gene, &marker).map(|r| &r["src"]));
                        }
                        let phenotype = format!("{marker} positive");
                        markers.push(json!({
                            "gene": gene,
                            "label": crate::phenotype::words(&phenotype, lang),
                            "phenotype": phenotype,
                            "level": pair.get("cpiclevel"),
                            "text": badge_text,
                            "src": row["src"],
                            "srcs": srcs,
                        }));
                    }
                    continue;
                }
                let hit = findings.iter().find(|f| f.gene.as_deref() == gene);
                if other.is_none()
                    && let Some(f) = hit
                    && actionable_phenotype(f.phenotype.as_deref())
                {
                    other = Some(json!({
                        "gene": f.gene,
                        "label": format!("{} {}", f.gene.as_deref().unwrap_or("None"), crate::phenotype::short(f.phenotype.as_deref(), lang)),
                        "phenotype": f.phenotype,
                        "level": pair.get("cpiclevel"),
                        "text": pack.text("pgx.badge", lang, &[
                            ("gene", P::from(f.gene.as_deref())),
                            ("phenotype", P::from(crate::phenotype::words_opt(f.phenotype.as_deref(), lang))),
                            ("level", P::from(level)),
                        ])?,
                        "src": f.src,
                        "srcs": [f.src],
                    }));
                }
            }
            markers.extend(other);
            let badge = one_badge(markers);
            medications.push(json!({
                "name": med.get("name"),
                "strength": med.get("strength"),
                "since": med.get("started"),
                "src": med.get("src_id"),
                "pgx": badge,
            }));
        }
    }

    let mut genome = Value::Null;
    // the minor rule shows no number here: it would say that a child has a hidden result
    let hidden = ev.genome_withheld_sensitive;
    let any_withheld = hidden != 0;
    let hla = hla_positives(hla_rows);
    if genome_ok && (!on_file.is_empty() || !hla.is_empty() || any_withheld) {
        let is_hla = |gene: Option<&str>| gene.is_some_and(|g| g.starts_with("HLA-"));
        let pgx: Vec<_> = findings
            .iter()
            .filter(|f| {
                f.category.as_deref() == Some("pgx")
                    && !is_hla(f.gene.as_deref())
                    && actionable_phenotype(f.phenotype.as_deref())
            })
            .collect();
        let carriers = findings
            .iter()
            .filter(|f| f.category.as_deref() == Some("carrier"))
            .count();
        let join = |parts: &[Option<&str>]| {
            parts
                .iter()
                .flatten()
                .filter(|x| !x.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join(" ")
        };
        let mut chips: Vec<String> = pgx
            .iter()
            .map(|f| {
                let s = crate::phenotype::short(f.phenotype.as_deref(), lang);
                join(&[f.gene.as_deref(), f.diplotype.as_deref(), Some(&s)])
            })
            .collect();
        chips.extend(
            hla.iter()
                .map(|(marker, _)| crate::phenotype::words(&format!("{marker} positive"), lang)),
        );
        chips.extend(
            findings
                .iter()
                .filter(|f| f.category.as_deref() == Some("risk_marker") && f.call_state.as_deref() == Some("alt"))
                .map(|f| join(&[f.gene.as_deref(), f.rsid.as_deref()])),
        );
        let summary = [
            ("pgx", (pgx.len() + hla.len()) as i64),
            ("carrier", carriers as i64),
            ("hidden", hidden),
        ]
        .iter()
        .map(|(k, n)| pack.text(&format!("genome.summary.{k}"), lang, &[("n", P::I(*n))]))
        .collect::<std::result::Result<Vec<_>, _>>()?
        .join(" · ");
        let assay = ev.genome_assay.clone().unwrap_or_default();
        let source = assay
            .get("source_tool")
            .filter(|v| truthy(v))
            .or_else(|| assay.get("pipeline"))
            .cloned()
            .unwrap_or(Value::Null);
        genome = json!({"summary": summary, "chips": chips, "hidden": hidden, "source": source});
    }

    let prof = &ev.profile;
    let mut parts: Vec<String> = Vec::new();
    if let Some(sex) = prof.sex_at_birth.as_deref().filter(|s| ["female", "male"].contains(s)) {
        parts.push(pack.text(&format!("sex.{sex}"), lang, &[])?);
    }
    if let Some(age) = prof.age_on(as_of) {
        parts.push(age.to_string());
    }
    if let Some(country) = prof.country.as_deref().filter(|c| !c.is_empty()) {
        parts.push(match COUNTRIES.iter().find(|(code, _)| *code == country) {
            Some((_, names)) => langs::pick(names, lang).to_string(),
            None => country.to_string(),
        });
    }
    let fresh = body.get("freshness").and_then(Value::as_object).unwrap_or(&empty);
    let days_since = |k: &str| {
        fresh
            .get(k)
            .and_then(Value::as_str)
            .and_then(parse_date)
            .map(|d| (as_of - d).num_days())
    };
    // "today" for a count of 0 days, never "0 days ago".
    let ago = |key: &str, n: i64| match n {
        0 => pack.text(&format!("{key}.today"), lang, &[]),
        _ => pack.text(key, lang, &[("n", P::I(n))]),
    };
    if labs_ok && let Some(n) = days_since("labs") {
        parts.push(ago("subtitle.lab", n)?);
    }
    if wear_ok && let Some(n) = days_since("wearables") {
        parts.push(ago("subtitle.wearables", n)?);
    }

    let changes_vs = match prev_draw {
        Some(d) if !changes.is_empty() => json!(iso(d)),
        _ => Value::Null,
    };
    let generated = Utc::now().trunc_subsecs(0).format("%Y-%m-%dT%H:%M:%SZ").to_string();
    Ok(json!({
        "profile": ev.slug,
        "as_of": iso(as_of),
        "subtitle": parts.join(" · "),
        "systems": systems,
        "medications": medications,
        "changes": changes,
        "changes_vs": changes_vs,
        "not_measured_this_time": not_this_time,
        "due": due,
        "prevention_due": prevention_due,
        "prevention_withheld": prevention_withheld,
        "genome": genome,
        "state_hash": body.get("state_hash"),
        "rules_version": body.get("rules"),
        "generated_at": generated,
    }))
}
