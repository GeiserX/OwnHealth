//! Render a state body for a reader (`state/rendering.py`): localized text, unit preference, identity
//! mode, scopes. Rendering never touches the body or its hash. The output is the `get_health_status`
//! data block of mcp.md 5.1 plus the envelope fields only lane E knows.

use std::collections::BTreeSet;

use chrono::NaiveDate;
use ownhealth_core::issuer::{self, GroupsShown, Reader};
use ownhealth_core::observations::CATEGORIES;
use ownhealth_core::text::untrusted;
use ownhealth_core::visibility::{Audience, Domain, Fact};
use ownhealth_core::{Error, Result};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::engine::{parse_date, rcv_percent};
use crate::num;
use crate::pack::{P, Pack, PackError, int, text, truthy};

pub const LAB_KINDS: [&str; 4] = ["lab_range", "rcv", "baseline", "trend"];

fn kind_of(reason: &str) -> Option<&'static str> {
    Some(match reason {
        "LAB_HIGH" | "LAB_LOW" | "LAB_ABNORMAL" => "lab_range",
        "RCV_CHANGE" => "rcv",
        "BASELINE_OUT" => "baseline",
        "TREND_UP" | "TREND_DOWN" => "trend",
        "GENE_DRUG" => "gene_drug",
        _ => return None,
    })
}

/// `round(window_days / 30.44)`, Python's banker's rounding of a float.
pub fn window_months(pack: &Pack, rule_id: &str) -> i64 {
    let days = int(pack.rule(rule_id).and_then(|r| r.get("window_days"))).unwrap_or(0);
    (days as f64 / 30.44).round_ties_even() as i64
}

/// The Due words of a lab gap of the rule pack (the dashboard card, the Due screen, the calendar feed):
/// what is missing and, in words, what the rule asks for. A stale series names its window; a
/// never-measured analyte names the medicine or the age that makes the rule apply, from the rule's
/// `when`. The rule id is not in the shipped sentence: it stays in the row's `rule` field. It is
/// still passed as `{rule}`, and a missing `due.never.*` key falls back to `due.never`, so an
/// install's override `templates.yaml` written before these words keeps rendering.
pub fn due_why(pack: &Pack, rule_id: &str, never: bool, lang: &str) -> std::result::Result<String, PackError> {
    let rule = ("rule", P::from(rule_id));
    if !never {
        return pack.text(
            "due.stale",
            lang,
            &[rule, ("window_months", P::I(window_months(pack, rule_id)))],
        );
    }
    let when = pack
        .rule(rule_id)
        .and_then(|r| r.get("when"))
        .and_then(Value::as_object);
    let reason = if when.is_some_and(|w| w.contains_key("taking")) {
        Some(pack.text("due.never.taking", lang, std::slice::from_ref(&rule)))
    } else {
        when.and_then(|w| int(w.get("min_age")))
            .map(|age| pack.text("due.never.from_age", lang, &[rule.clone(), ("age", P::I(age))]))
    };
    match reason {
        Some(Ok(words)) => Ok(words),
        _ => pack.text("due.never", lang, &[rule]),
    }
}

/// The `canonical` block in the reader's unit preference, from the normalizer (lane A). None when no
/// conversion applies or the normalizer cannot convert (the printed value stays).
pub fn convert(group: Option<&str>, value: Option<&str>, unit: Option<&str>, units: &str) -> Option<Value> {
    if units == "as_reported" {
        return None;
    }
    let group = group.filter(|g| !g.is_empty())?;
    let value = value?;
    let unit = unit.filter(|u| !u.is_empty())?;
    let target = ownhealth_normalize::group_units(group)?
        .into_iter()
        .find(|(k, _)| k == units)
        .map(|(_, v)| v)
        .filter(|t| !t.is_empty())?;
    let source = ownhealth_normalize::to_ucum(unit).filter(|s| !s.is_empty())?;
    if target == source {
        return None;
    }
    let v: Decimal = num::parse(value)?;
    let out = ownhealth_normalize::convert(v, &source, &target, group)
        .ok()
        .flatten()?;
    Some(json!({"value": num::num(&out), "unit": target}))
}

fn s<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    m.get(k).and_then(Value::as_str)
}

fn list<'a>(body: &'a Value, key: &str) -> impl Iterator<Item = &'a Map<String, Value>> + 'a {
    body.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
}

/// The observation categories `audience` may read, as a SQL boolean on `alias`, sensitive rows
/// included: [`Audience::observation_sql`] without its sensitivity half. The engine counts sensitive
/// rows itself and never evaluates them.
fn categories_sql(audience: &Audience, alias: &str) -> String {
    let quoted = |held: bool| -> String {
        CATEGORIES
            .iter()
            .filter(|c| !held || audience.has(Domain::of_observation(c)))
            .map(|c| format!("'{c}'"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut clauses = Vec::new();
    let held = quoted(true);
    if !held.is_empty() {
        clauses.push(format!("{alias}.category in ({held})"));
    }
    // a category outside the table counts as labs, as category_scope does
    if audience.has(Domain::Labs) {
        clauses.push(format!("{alias}.category not in ({})", quoted(false)));
    }
    if clauses.is_empty() {
        "false".into()
    } else {
        format!("({})", clauses.join(" or "))
    }
}

/// One reader's view of one current state body (`known_at` None). The body and its hash stay the
/// same for every reader. A reader who lacks an observation category gets the flags, stale and
/// never-measured gaps, pending and corrected rows and lab freshness of its own rows: the body
/// evaluates the newest point of each group across every category, so a newer hidden row would
/// hide the reader's own flag or gap, and its absence would tell the reader that row exists.
pub struct StateView<'a> {
    body: &'a Value,
    /// The reader's own evaluation as a body, when its categories leave rows out. Never hashed or
    /// stored.
    own: Option<Value>,
    profile_id: Uuid,
    audience: Audience,
    sensitive: i64,
    minor: i64,
}

impl StateView<'_> {
    pub fn body(&self) -> &Value {
        self.body
    }

    /// Where the observation sections come from: the reader's own evaluation, else the body.
    fn own(&self) -> &Value {
        self.own.as_ref().unwrap_or(self.body)
    }

    fn named_groups(&self) -> impl Iterator<Item = &str> {
        ["pending", "corrections"]
            .into_iter()
            .flat_map(|key| list(self.own(), key))
            .filter_map(|m| s(m, "group"))
    }
}

/// The view of `body` for `audience`. A reader with every observation category and the genome reads
/// the body as it is. Any other reader's observation sections and counts come from an evaluation of
/// the rows it may read; the sensitive count covers only the domains it holds.
pub async fn state_view<'a>(
    conn: &mut PgConnection,
    audience: Audience,
    profile_id: Uuid,
    body: &'a Value,
    as_of: NaiveDate,
) -> Result<StateView<'a>> {
    let genome = audience.has(Domain::Genome);
    let every = [Domain::Labs, Domain::Vitals, Domain::Wearables]
        .into_iter()
        .all(|d| audience.has(d));
    let (own, sensitive, minor) = if every && genome {
        let count = |k: &str| body["withheld"][k].as_i64().unwrap_or(0);
        (None, count("sensitive"), count("minor_rule"))
    } else {
        let pack = crate::load_pack()?;
        let within = categories_sql(&audience, "o");
        let ev = crate::engine::evaluate_within(&mut *conn, profile_id, as_of, &pack, None, None, &within).await?;
        let (sensitive, minor) = if genome {
            (ev.genome_withheld_sensitive, ev.genome_withheld_minor)
        } else {
            (0, 0)
        };
        let own = crate::body_from(&ev, &pack);
        (Some(own), ev.withheld_sensitive + sensitive, minor)
    };
    Ok(StateView {
        body,
        own,
        profile_id,
        audience,
        sensitive,
        minor,
    })
}

/// What a never-measured or stale gap of `rule_id` depends on: the lab series it names, the
/// medicines a `when: {taking}` condition or a gene_lab rule's `drugs` read, and the genome findings
/// a gene_lab rule reads. The engine reads only non-sensitive medicines and findings. None for a
/// rule the pack does not hold: an unclassified gap is never shown.
fn gap_facts(pack: &Pack, rule_id: &str) -> Option<Vec<Fact>> {
    let rule = pack.rule(rule_id)?;
    let gene_lab = rule.get("kind").and_then(Value::as_str) == Some("gene_lab");
    let taking = rule
        .get("when")
        .and_then(Value::as_object)
        .is_some_and(|when| when.contains_key("taking"));
    let drugs = gene_lab && rule.get("drugs").is_some_and(truthy);
    let mut facts = vec![Fact::new(Domain::Labs, false)];
    if gene_lab {
        facts.push(Fact::new(Domain::Genome, false));
    }
    if taking || drugs {
        facts.push(Fact::new(Domain::Records, false));
    }
    Some(facts)
}

/// Only resolve labs for rows the reader will see. Showing a lab records a read.
pub async fn groups_of(conn: &mut PgConnection, reader: &impl Reader, view: &StateView<'_>) -> Result<GroupsShown> {
    if !view.audience.has(Domain::Labs) {
        return Ok(GroupsShown::default());
    }
    issuer::shown_groups(conn, reader, view.profile_id, view.named_groups()).await
}

/// Render a reader's view with the given pack. Every group the
/// body names hides its lab part; [`render_shown`] shows it as a reader may see it.
pub fn render_with(pack: &Pack, view: &StateView<'_>, lang: &str, units: &str, identity_mode: &str) -> Result<Value> {
    render_shown(pack, view, lang, units, identity_mode, &GroupsShown::default())
}

/// [`render_with`], with the groups the body names shown as `groups` says ([`groups_of`]).
pub fn render_shown(
    pack: &Pack,
    view: &StateView<'_>,
    lang: &str,
    units: &str,
    identity_mode: &str,
    groups: &GroupsShown,
) -> Result<Value> {
    let body = view.body;
    let own = view.own();
    let lang = ownhealth_core::langs::lang_or_default(lang);
    let as_of = body
        .get("as_of")
        .and_then(Value::as_str)
        .and_then(parse_date)
        .ok_or_else(|| Error::Invalid("state body without as_of".into()))?;
    let mode = if ["full", "pseudonymous", "minimal"].contains(&identity_mode) {
        identity_mode
    } else {
        "pseudonymous"
    };
    let allowed = |domain| view.audience.has(domain);
    // each of the status's four domains the reader lacks, whatever the body holds: a name that
    // appeared with the first lab or genome row would tell the reader that row exists. Vitals is not
    // one of them: the status names no vitals section, and the contract goldens hold these four.
    let by_scope: BTreeSet<&str> = [
        ("genome", Domain::Genome),
        ("labs", Domain::Labs),
        ("records", Domain::Records),
        ("wearables", Domain::Wearables),
    ]
    .into_iter()
    .filter(|(_, domain)| !allowed(*domain))
    .map(|(name, _)| name)
    .collect();
    let when = |d: Option<&str>| -> Result<Value> {
        let Some(d) = d else { return Ok(Value::Null) };
        if mode != "minimal" {
            return Ok(json!(d));
        }
        let day = parse_date(d).ok_or_else(|| Error::Invalid(format!("bad date {d}")))?;
        Ok(json!(pack.text(
            "days_ago",
            lang,
            &[("n", P::I((as_of - day).num_days()))]
        )?))
    };
    let when_s = |d: Option<&str>| -> Result<String> { Ok(when(d)?.as_str().map(str::to_string).unwrap_or_default()) };
    // "on 2026-09-14", or "425 days ago" in minimal mode
    let on = |d: Option<&str>| -> Result<String> {
        if mode != "minimal" {
            Ok(pack.text("on_date", lang, &[("date", P::from(d))])?)
        } else {
            when_s(d)
        }
    };

    let mut flags: Vec<Value> = Vec::new();
    for f in list(own, "flags") {
        let reason = s(f, "reason").unwrap_or_default();
        let rule_id = s(f, "rule").unwrap_or_default();
        // A pack override may map a lab flag to its own reason code: the rule's kind then says what it is.
        let kind = kind_of(reason)
            .map(str::to_string)
            .or_else(|| pack.rule(rule_id).and_then(|r| r.get("kind")).map(text));
        let kind = match kind {
            Some(k) if LAB_KINDS.contains(&k.as_str()) || k == "gene_drug" => k,
            _ => {
                return Err(PackError(format!("flag reason {reason} of rule {rule_id} has no known kind")).into());
            }
        };
        let is_lab = LAB_KINDS.contains(&kind.as_str());
        let domain_ok = if is_lab {
            allowed(Domain::Labs)
        } else {
            allowed(Domain::Genome) && allowed(Domain::Records)
        };
        if !domain_ok {
            continue;
        }
        let mut out = Map::new();
        out.insert("rank".into(), json!(flags.len() + 1));
        out.insert(
            "kind".into(),
            json!(if kind == "lab_range" {
                "out_of_range"
            } else {
                kind.as_str()
            }),
        );
        out.insert("rule".into(), json!(rule_id));
        let empty = Map::new();
        let rule = pack.rule(rule_id).unwrap_or(&empty);
        let unit = s(f, "unit");
        let unit_txt = unit.unwrap_or_default();
        let value = s(f, "value");
        // numbers inside the sentence follow the language; the structured fields stay plain
        let loc = |v: Option<&str>| P::from(v.map(|x| num::localized(x, lang)));
        let text_out;
        if is_lab {
            let group = s(f, "group").unwrap_or_default();
            let name = pack.name(group, lang);
            let loinc = s(f, "loinc")
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .or_else(|| pack.default_loinc(group));
            out.insert(
                "code".into(),
                loinc.map_or(Value::Null, |l| json!(format!("LOINC:{l}"))),
            );
            out.insert("name".into(), json!(name));
            out.insert("value".into(), f.get("value").cloned().unwrap_or(Value::Null));
            out.insert("unit".into(), f.get("unit").cloned().unwrap_or(Value::Null));
            out.insert("date".into(), when(s(f, "date"))?);
            if kind == "lab_range" {
                out.insert("range".into(), f.get("ref").cloned().unwrap_or(Value::Null));
                out.insert("flag".into(), f.get("flag").cloned().unwrap_or(Value::Null));
                text_out = pack.text(
                    reason,
                    lang,
                    &[
                        ("name", P::from(&name)),
                        ("value", loc(value)),
                        ("unit", P::from(unit_txt)),
                        ("ref", P::from(s(f, "ref").unwrap_or_default())),
                        ("flag", P::from(s(f, "flag"))),
                        ("when", P::from(on(s(f, "date"))?)),
                    ],
                )?;
            } else if kind == "rcv" {
                let rcv_pct = rcv_percent(rule);
                out.insert("previous".into(), f.get("prev").cloned().unwrap_or(Value::Null));
                out.insert("change_pct".into(), f.get("change_pct").cloned().unwrap_or(Value::Null));
                out.insert("rcv_pct".into(), json!(rcv_pct));
                text_out = pack.text(
                    "RCV_CHANGE",
                    lang,
                    &[
                        ("name", P::from(&name)),
                        ("prev", loc(s(f, "prev"))),
                        ("value", loc(value)),
                        ("unit", P::from(unit_txt)),
                        ("change_pct", loc(s(f, "change_pct"))),
                        ("rcv_pct", P::from(num::localized(&rcv_pct.to_string(), lang))),
                        ("prev_date", P::from(when_s(s(f, "prev_date"))?)),
                    ],
                )?;
            } else if kind == "baseline" {
                // the src list is the earlier results the set point is the mean of, then this one
                let n = f
                    .get("src")
                    .and_then(Value::as_array)
                    .map_or(0, |a| a.len().saturating_sub(1));
                for k in ["set_point", "low", "high"] {
                    out.insert(k.into(), f.get(k).cloned().unwrap_or(Value::Null));
                }
                out.insert("points".into(), json!(n));
                text_out = pack.text(
                    reason,
                    lang,
                    &[
                        ("name", P::from(&name)),
                        ("value", loc(value)),
                        ("unit", P::from(unit_txt)),
                        ("low", loc(s(f, "low"))),
                        ("high", loc(s(f, "high"))),
                        ("n", P::I(i64::try_from(n).unwrap_or(0))),
                        ("when", P::from(on(s(f, "date"))?)),
                    ],
                )?;
            } else {
                let points = int(rule.get("points")).unwrap_or(3);
                out.insert("points".into(), json!(points));
                out.insert("slope_per_year".into(), f.get("slope").cloned().unwrap_or(Value::Null));
                text_out = pack.text(
                    reason,
                    lang,
                    &[
                        ("name", P::from(&name)),
                        ("n", P::I(points)),
                        ("slope", loc(s(f, "slope"))),
                        ("value", loc(value)),
                        ("unit", P::from(unit_txt)),
                        ("when", P::from(on(s(f, "date"))?)),
                    ],
                )?;
            }
            if let Some(c) = convert(Some(group), value, unit, units) {
                out.insert("canonical".into(), c);
            }
        } else {
            let drug = capitalize(s(f, "drug").unwrap_or_default());
            out.insert("drug".into(), json!(drug));
            out.insert("gene".into(), f.get("gene").cloned().unwrap_or(Value::Null));
            out.insert("phenotype".into(), f.get("phenotype").cloned().unwrap_or(Value::Null));
            out.insert("guideline".into(), json!("CPIC"));
            text_out = pack.text(
                "GENE_DRUG",
                lang,
                &[
                    ("drug", P::from(&drug)),
                    ("gene", P::from(s(f, "gene"))),
                    (
                        "phenotype",
                        P::from(s(f, "phenotype").map(|p| crate::phenotype::words(p, lang))),
                    ),
                ],
            )?;
        }
        out.insert(
            "text".into(),
            json!(text_out.split_whitespace().collect::<Vec<_>>().join(" ")),
        );
        out.insert("src".into(), f.get("src").cloned().unwrap_or(Value::Null));
        out.retain(|_, v| !v.is_null());
        flags.push(Value::Object(out));
    }

    let labs_ok = allowed(Domain::Labs);
    // a gap names its rule, and a rule that reads medicines or genome findings tells what they hold
    let gap_shown = |gap: &Map<String, Value>| {
        gap_facts(pack, s(gap, "rule").unwrap_or_default()).is_some_and(|facts| view.audience.sees_all(facts))
    };
    let mut stale = Vec::new();
    for st in list(own, "stale").filter(|gap| gap_shown(gap)) {
        let rule = s(st, "rule").unwrap_or_default();
        let months = window_months(pack, rule);
        let name = pack.name(s(st, "group").unwrap_or_default(), lang);
        let last = when(s(st, "last"))?;
        stale.push(json!({
            "name": name,
            "last": last,
            "window_months": months,
            "rule": st.get("rule"),
            "text": pack.text("STALE", lang, &[
                ("name", P::from(&name)),
                ("last", P::from(last.as_str())),
                ("window_months", P::I(months)),
            ])?,
            "src": st.get("src"),
        }));
    }
    let mut never = Vec::new();
    for n in list(own, "never_measured").filter(|gap| gap_shown(gap)) {
        let name = pack.name(s(n, "group").unwrap_or_default(), lang);
        never.push(json!({
            "name": name,
            "rule": n.get("rule"),
            "text": pack.text("NEVER_MEASURED", lang, &[("name", P::from(&name)), ("rule", P::from(s(n, "rule")))])?,
        }));
    }
    let records_ok = allowed(Domain::Records);
    let meds = |key: &str| -> Result<Vec<Value>> {
        if !records_ok {
            return Ok(Vec::new());
        }
        list(body, key)
            .map(|m| {
                let name = [s(m, "name"), s(m, "strength")]
                    .into_iter()
                    .flatten()
                    .filter(|x| !x.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                Ok(json!({"name": name, "since": when(s(m, "since"))?, "src": m.get("src")}))
            })
            .collect()
    };
    let mut conditions = Vec::new();
    if records_ok {
        for c in list(body, "conditions") {
            conditions.push(json!({
                "name": c.get("name"),
                "verification": c.get("verification"),
                "since": when(s(c, "since"))?,
                "src": c.get("src"),
            }));
        }
    }
    let mut notes = Vec::new();
    if mode != "minimal" {
        for n in list(body, "notes") {
            let origin = if s(n, "author_kind") == Some("agent") {
                "agent_note"
            } else {
                "person_note"
            };
            notes.push(json!({
                "author_kind": n.get("author_kind"),
                "date": when(s(n, "date"))?,
                "text": untrusted(s(n, "text"), origin)?,
                "src": n.get("src"),
            }));
        }
    }
    // a pending or corrected row of an unmapped group (`name@labnorte`) names the lab of its report,
    // shown as the caller's reader may see it, by the rule that also reopens the group (groups_of)
    let group_name = |g: &str| pack.name(&groups.group_shown(g), lang);
    let mut pending = Vec::new();
    if labs_ok {
        for p in list(own, "pending") {
            pending.push(json!({
                "name": group_name(s(p, "group").unwrap_or_default()),
                "date": when(s(p, "date"))?,
                "src": p.get("src"),
            }));
        }
    }
    let mut corrections = Vec::new();
    if labs_ok {
        for c in list(own, "corrections") {
            let fact = format!(
                "{} {} {}",
                group_name(s(c, "group").unwrap_or_default()),
                c.get("value").map(text).unwrap_or_else(|| "None".into()),
                s(c, "unit").unwrap_or_default()
            );
            let mut item = Map::new();
            item.insert(
                "fact".into(),
                json!(format!("{} ({})", fact.trim(), when_s(s(c, "date"))?)),
            );
            item.insert("status".into(), c.get("status").cloned().unwrap_or(Value::Null));
            item.insert("on".into(), when(s(c, "on"))?);
            item.insert("src".into(), c.get("src").cloned().unwrap_or(Value::Null));
            if let Some(reason) = s(c, "reason").filter(|r| !r.is_empty())
                && mode != "minimal"
            {
                item.insert("reason".into(), untrusted(Some(reason), "person_note")?);
            }
            corrections.push(Value::Object(item));
        }
    }
    let empty = Map::new();
    let fresh = own.get("freshness").and_then(Value::as_object).unwrap_or(&empty);
    let mut freshness = Map::new();
    for (domain, scope) in [
        ("labs", Domain::Labs),
        ("wearables", Domain::Wearables),
        ("genome", Domain::Genome),
    ] {
        if let Some(d) = fresh.get(domain).filter(|v| truthy(v))
            && allowed(scope)
        {
            freshness.insert(domain.into(), when(d.as_str())?);
        }
    }

    let mut limitations: Vec<String> = pack
        .limitations
        .iter()
        .map(|code| pack.text(code, lang, &[]))
        .collect::<Result<_, _>>()?;
    let sensitive = view.sensitive;
    if sensitive > 0 {
        limitations.push(pack.text("SENSITIVE_EXCLUDED", lang, &[("n", P::I(sensitive))])?);
    }
    let minor = view.minor;
    Ok(json!({
        "profile": body.get("profile"),
        "as_of": body.get("as_of"),
        "lang": lang,
        "identity_mode": mode,
        "rules_version": body.get("rules"),
        "state_hash": body.get("state_hash"),
        "data": {
            "flags": flags,
            "medications": meds("medications")?,
            "supplements": meds("supplements")?,
            "active_conditions": conditions,
            "never_measured": never,
            "stale": stale,
            "pending": pending,
            "corrections": corrections,
            "notes": notes,
            "data_freshness": freshness,
        },
        "withheld": {
            "sensitive": sensitive,
            "by_scope": by_scope.into_iter().collect::<Vec<_>>(),
            "minor_rule": minor,
        },
        "limitations": limitations,
        "notice": pack.text("notice", lang, &[])?,
    }))
}

/// Python's `str.capitalize()`: the first character upper, the rest lower.
pub fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars.flat_map(char::to_lowercase)).collect(),
        None => String::new(),
    }
}
