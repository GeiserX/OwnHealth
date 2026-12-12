//! Reconcile the measurement with the evidence that supplied its reference range.
//! A correction may replace the value's unit. It cannot change what the lab sent.
use crate::sent::{self, SentRange};
use crate::store::{BandInput, resolve_stored_range, stored_flag};
use crate::{
    BoundsJudge, BoundsSource, JudgeIn, JudgingContext, RangeOutcome, RefBasis, ResolvedRange, ReviewedUnit,
    ValueSource, read_basis, resource_language, units, value_ucum,
};
use ownhealth_core::acceptance::Check;
use ownhealth_core::observations::{Approval, Observation};
use ownhealth_core::{Error, Result};
use rust_decimal::Decimal;
use serde_json::Value;
use sqlx::PgConnection;

#[derive(Clone, Copy)]
pub enum LabEvent<'a> {
    New(BoundsSource),
    Approve(Approval<'a>),
    Replace,
    Rederive,
    /// Retain the persisted decision, recovering missing pre-migration evidence.
    Read,
}

#[derive(Clone)]
pub struct LabInput<'a> {
    pub event: LabEvent<'a>,
    pub source: ValueSource<'a>,
    pub lang: &'a str,
    pub value: Option<Decimal>,
    pub comparator: Option<&'a str>,
    pub code: Option<&'a str>,
    pub printed: Option<&'a str>,
    pub display: Option<&'a str>,
    pub ucum: Option<&'a str>,
    pub printed_flag: Option<&'a str>,
    pub flag: Option<&'a str>,
    pub text: Option<&'a str>,
    pub low: Option<Decimal>,
    pub high: Option<Decimal>,
    pub applies: Option<&'a Value>,
    pub basis: Option<&'a RefBasis>,
}

pub struct LabJudgment {
    pub resolved: ResolvedRange,
    pub text: Option<String>,
    pub source_code: Option<String>,
    pub flag: Option<String>,
    pub checks: Vec<Check>,
}

impl LabJudgment {
    /// The bounds a numeric reader can show on the value's axis. Evidence
    /// retained in the database is deliberately separate.
    pub fn comparable_bounds(&self) -> (Option<Decimal>, Option<Decimal>) {
        match self.resolved.outcome() {
            RangeOutcome::Band(r) | RangeOutcome::KeptStored(r) => (r.low, r.high),
            _ => (None, None),
        }
    }
}

/// Match the complete pair on an old row, or just the omitted end of an edit.
/// An ambiguous match can never become a dimensionless numeric range.
fn recover(ranges: &[SentRange], low: Option<Decimal>, high: Option<Decimal>, partial: bool, lang: &str) -> RefBasis {
    let mut matches = ranges.iter().filter(|r| {
        if partial {
            low.is_none_or(|n| r.low == Some(n)) && high.is_none_or(|n| r.high == Some(n))
        } else {
            (low, high) == (r.low, r.high)
        }
    });
    let first = matches.next();
    let mut basis = read_basis(BoundsSource::Received, None, lang);
    if let Some(first) = first
        && matches.all(|r| units::same_scale(first.unit.as_deref(), r.unit.as_deref()))
    {
        basis.unit = first.unit.clone();
    } else {
        basis.uncertain = true;
    }
    basis
}

impl<'a> LabInput<'a> {
    pub fn stored(row: &'a Observation, source: ValueSource<'a>) -> Self {
        Self {
            event: LabEvent::Read,
            source,
            lang: "en",
            value: row.value_num,
            comparator: row.value_cmp.as_deref(),
            code: row.value_code.as_deref(),
            printed: Some(&row.printed_value),
            display: row.printed_unit.as_deref(),
            ucum: row.unit_ucum.as_deref(),
            printed_flag: row.printed_flag.as_deref(),
            flag: row.interpretation.as_deref(),
            text: row.printed_ref_range.as_deref(),
            low: row.ref_low,
            high: row.ref_high,
            applies: row.ref_applies.as_ref(),
            basis: row.basis(),
        }
    }

    pub fn resolve(&self, ctx: &JudgingContext) -> Result<LabJudgment> {
        self.decide(Some(ctx), &mut BoundsJudge::default())
    }

    pub fn read(&self, cache: &mut BoundsJudge) -> Result<LabJudgment> {
        self.decide(None, cache)
    }

    fn decide(&self, ctx: Option<&JudgingContext>, cache: &mut BoundsJudge) -> Result<LabJudgment> {
        let changed = |name: &str| matches!(self.event,LabEvent::Approve(Approval::Review(c)) if c.contains(name));
        // a code a reviewer gave must name a unit we read, on the scale of the display unit
        if changed("unit_ucum")
            && let Some(code) = self.ucum
        {
            let read = crate::units::to_ucum(Some(code)).filter(|u| crate::units::parse_ucum(u).is_ok());
            if read.is_none() {
                return Err(Error::Invalid(format!(
                    "unit_ucum: {code:?} is not a UCUM unit we read"
                )));
            }
            if !crate::units::same_scale(crate::units::unit_of(None, self.display).as_deref(), read.as_deref()) {
                return Err(Error::Invalid(
                    "unit_ucum and printed_unit name units on different scales.".into(),
                ));
            }
        }
        let reviewed = match self.event {
            LabEvent::Approve(_) if changed("unit_ucum") => ReviewedUnit::Edit(self.ucum),
            LabEvent::Read | LabEvent::Rederive => ReviewedUnit::Stored {
                unit_ucum: self.ucum,
                display: self.display,
            },
            LabEvent::Replace => ReviewedUnit::Edit(None),
            _ => ReviewedUnit::Original,
        };
        let source_code = value_ucum(self.source, reviewed);
        let sent = self.source.resource;
        let numeric = self.value.is_some();
        let bounds = self.low.is_some() || self.high.is_some();
        // A persisted judgment already contains the writer's answer. For hot
        // reads reuse its flag and cache unit comparisons across the series.
        if matches!(self.event, LabEvent::Read) && !(sent.is_some() && self.basis.is_none() && bounds) {
            let comparable =
                numeric && bounds && cache.judge(self.low, self.high, self.basis, source_code.as_deref(), self.display);
            let outcome = if comparable {
                RangeOutcome::KeptStored(crate::RefRange {
                    low: self.low,
                    high: self.high,
                    text: self.text.unwrap_or_default().into(),
                    applies_to: self.applies.cloned().unwrap_or_default(),
                    low_inclusive: true,
                    high_inclusive: true,
                    text_code: None,
                })
            } else {
                RangeOutcome::Received {
                    low: self.low,
                    high: self.high,
                    applies: self.applies.cloned(),
                    band: None,
                }
            };
            let basis = self.basis.cloned().unwrap_or_else(|| RefBasis {
                source: if sent.is_some() {
                    BoundsSource::Received
                } else {
                    BoundsSource::Printed
                },
                unit: self.display.map(str::to_owned),
                lang: self.lang.into(),
                uncertain: false,
            });
            return Ok(LabJudgment {
                resolved: ResolvedRange {
                    outcome,
                    check: None,
                    basis,
                },
                source_code,
                flag: self.flag.map(str::to_owned),
                checks: vec![],
                text: self.text.map(str::to_owned),
            });
        }
        let unit = units::unit_of(source_code.as_deref(), self.display);
        let lang = self
            .basis
            .map(|b| b.lang.as_str())
            .or_else(|| sent.filter(|s| s.get("language").is_some()).map(resource_language))
            .unwrap_or(self.lang);
        let typed = changed("ref_low") || changed("ref_high");
        let origin = self.basis.map(|b| b.source).unwrap_or_else(|| {
            if sent.is_some() {
                BoundsSource::Received
            } else {
                BoundsSource::Printed
            }
        });
        let select = matches!(self.event, LabEvent::New(BoundsSource::Received))
            || (changed("effective_at")
                && origin == BoundsSource::Received
                && sent.is_some()
                && !changed("printed_ref_range"));
        let (original, ranges) = sent
            .filter(|_| select || self.basis.is_none())
            .and_then(|s| ownhealth_core::fhir::value_part(s, self.source.part, self.source.loinc))
            .map(sent::ranges)
            .unwrap_or_default();
        let mut text = self.text.map(str::to_owned);
        let (mut low, mut high, mut applies) = (self.low, self.high, self.applies.cloned());
        let mut fresh = false;
        let basis = if typed {
            let kept_low = low.filter(|_| !changed("ref_low"));
            let kept_high = high.filter(|_| !changed("ref_high"));
            if kept_low.is_some() || kept_high.is_some() {
                let kept = self.basis.cloned().unwrap_or_else(|| {
                    if sent.is_some() {
                        recover(&ranges, kept_low, kept_high, true, lang)
                    } else {
                        read_basis(BoundsSource::Printed, unit.as_deref(), lang)
                    }
                });
                if kept.uncertain || (sent.is_some() && kept.unit.is_none()) {
                    return Err(Error::Invalid("The unit of the kept reference bound cannot be told: type both bounds, or clear the other one.".into()));
                }
                if !units::same_scale(kept.unit.as_deref(), unit.as_deref()) {
                    return Err(Error::Invalid(format!(
                        "The kept reference bound is in {}, not in the value's unit: type both bounds, or clear the other one.",
                        kept.unit.as_deref().unwrap_or("no unit")
                    )));
                }
            }
            if let Some(t) = self.text {
                let typed = crate::parse_manual_range(t)
                    .ok_or_else(|| Error::Invalid("Reference range could not be understood.".into()))?;
                if (typed.low, typed.high) != (low, high) {
                    return Err(Error::Invalid(
                        "The reference range and the typed bounds disagree.".into(),
                    ));
                }
            }
            fresh = true;
            read_basis(BoundsSource::Typed, unit.as_deref(), "en")
        } else if select {
            let picked = sent::pick_sent_range(
                &ranges,
                ctx.ok_or(Error::NotImplemented("missing lab timing"))?,
                lang,
                original.as_deref(),
            );
            low = picked.low;
            high = picked.high;
            text = picked.text;
            applies = picked.applies.filter(|a| !a.is_empty()).map(Value::Object);
            read_basis(
                BoundsSource::Received,
                picked.unit.as_deref().or(original.as_deref()),
                lang,
            )
        } else if let LabEvent::New(kind) = self.event {
            fresh = true;
            read_basis(kind, unit.as_deref(), lang)
        } else if changed("printed_ref_range") || (changed("unit_ucum") && origin == BoundsSource::Printed) {
            fresh = true;
            read_basis(BoundsSource::Printed, unit.as_deref(), lang)
        } else if let Some(b) = self.basis {
            let mut basis = read_basis(b.source, b.unit.as_deref(), &b.lang);
            basis.uncertain = b.uncertain;
            basis
        } else if sent.is_some() && bounds {
            recover(&ranges, low, high, false, lang)
        } else {
            read_basis(
                origin,
                if sent.is_some() {
                    original.as_deref()
                } else {
                    unit.as_deref()
                },
                lang,
            )
        };
        let band = BandInput {
            printed_ref_range: text.as_deref(),
            ref_low: low,
            ref_high: high,
            ref_applies: applies.as_ref(),
            basis: &basis,
            numeric_value: numeric,
            unit,
            fresh,
        };
        let resolved = if let Some(ctx) = ctx {
            resolve_stored_range(&band, ctx)?
        } else if matches!(self.event, LabEvent::Read) {
            // The old row stores the chosen endpoints, never reselect by today's age.
            let outcome = if numeric && cache.judge(low, high, Some(&basis), source_code.as_deref(), self.display) {
                RangeOutcome::KeptStored(crate::store::received_range(&band))
            } else {
                RangeOutcome::Received {
                    low,
                    high,
                    applies,
                    band: None,
                }
            };
            ResolvedRange {
                outcome,
                check: None,
                basis,
            }
        } else {
            return Err(Error::NotImplemented("missing lab timing"));
        };
        let (derived, checks) = crate::interpretation(&JudgeIn {
            value: self.value,
            comparator: self.comparator,
            text_code: self.code,
            printed_value: self.printed,
            range: resolved.range(),
            printed_flag: self.printed_flag,
        });
        let flag = stored_flag(derived, resolved.basis(), self.printed_flag);
        Ok(LabJudgment {
            resolved,
            source_code,
            flag,
            checks,
            text,
        })
    }
}

/// Apply the same decision to the rows the caller has already authorized.
/// The read projection is transient. It is never used to replace a stored row.
pub async fn project_labs(conn: &mut PgConnection, rows: &mut [Observation]) -> Result<()> {
    let ids: Vec<_> = rows
        .iter()
        .filter(|r| r.category == "laboratory")
        .map(|r| r.src_id.as_str())
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let refs: std::collections::HashMap<_, _> = sqlx::query_as::<_, (String, Option<String>)>(
        "select id, import_ref from src where kind='fhir_import' and id=any($1)",
    )
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let mut cache = BoundsJudge::default();
    for row in rows.iter_mut().filter(|r| r.category == "laboratory") {
        let reference = refs.get(&row.src_id);
        let source = ValueSource::stored(reference.is_some(), row, reference.and_then(Option::as_deref));
        let judgment = LabInput::stored(row, source).read(&mut cache)?;
        (row.ref_low, row.ref_high) = judgment.comparable_bounds();
        row.interpretation = judgment.flag;
    }
    Ok(())
}

/// Export keeps evidence on its own scale even when it cannot judge the value.
/// Never relabel ambiguous endpoints as if the current value supplied their unit.
pub fn export_lab(mut row: Observation, fhir: bool, reference: Option<&str>) -> Result<Value> {
    if row.category != "laboratory" {
        return Ok(row.fhir);
    }
    let source = ValueSource::stored(fhir, &row, reference);
    let judgment = LabInput::stored(&row, source).read(&mut BoundsJudge::default())?;
    // Fully judged rows already carry the writer's rendering, including its
    // edited timing and any display wording the source supplied. Only a legacy
    // import needs its previously unknown range basis projected into FHIR.
    if !fhir || row.basis().is_some() {
        return Ok(row.fhir);
    }
    row.interpretation = judgment.flag;
    if judgment.resolved.basis().uncertain {
        row.ref_low = None;
        row.ref_high = None;
        row.printed_ref_range = None;
    }
    row.ref_basis = Some(sqlx::types::Json(judgment.resolved.basis().clone()));
    let Value::Object(resource) = std::mem::take(&mut row.fhir) else {
        return Ok(Value::Null);
    };
    Ok(Value::Object(
        ownhealth_core::fhir::Judged::of_stored(&row)
            .from_part(ownhealth_core::fhir::ValuePart::of_import_ref(reference))
            .apply(resource),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ownhealth_core::observations::EffectiveTiming;
    use serde_json::json;
    use std::collections::BTreeSet;

    // Exhaust the small product instead of sampling it. In particular the last
    // component's value unit differs from the panel and its first component.
    #[test]
    fn sent_evidence_is_invariant_across_writers_and_readers() -> Result<()> {
        let ctx = |year| {
            let at = chrono::DateTime::parse_from_rfc3339(&format!("{year}-05-12T09:00:00+02:00")).expect("date");
            JudgingContext::new(
                EffectiveTiming::exact(at),
                None,
                chrono::NaiveDate::from_ymd_opt(2008, 5, 12),
            )
        };
        let edits = BTreeSet::from(["effective_at".to_owned()]);
        let kept = BTreeSet::from(["ref_low".to_owned(), "unit_ucum".to_owned()]);
        let no_edits = BTreeSet::new();
        for panel in [false, true] {
            for reverse in [false, true] {
                for kind in ["inherits", "different", "text", "age"] {
                    let unit = if kind == "text" { "/uL" } else { "mg/dL" };
                    let mut ranges = match kind {
                        "text" => vec![json!({"text":"<2.234"}), json!({"text":"<2,234"})],
                        "age" => vec![
                            json!({"high":{"value":100},"age":{"high":{"value":17,"code":"a"}}}),
                            json!({"high":{"value":130},"age":{"low":{"value":18,"code":"a"}}}),
                        ],
                        _ => vec![
                            json!({"high":{"value":100}}),
                            json!({"high":{"value":100,"unit":if kind=="different"{"mmol/L"}else{unit}}}),
                        ],
                    };
                    if reverse {
                        ranges.reverse();
                    }
                    let part = json!({"valueQuantity":{"value":120,"unit":unit,"code":unit,"system":"http://unitsofmeasure.org"},"referenceRange":ranges});
                    let other = json!({"valueQuantity":{"value":4,"unit":"mmol/L"}});
                    let (mut resource, reference) = if panel {
                        (
                            json!({"valueQuantity":other["valueQuantity"],"component":[other,part]}),
                            "b/Observation/x#component1",
                        )
                    } else {
                        (part, "b/Observation/x")
                    };
                    resource["language"] = json!("es-ES");
                    let input = LabInput {
                        event: LabEvent::New(BoundsSource::Received),
                        source: ValueSource::new(true, Some(&resource), Some(reference), None),
                        lang: "en",
                        value: Some(Decimal::from(120)),
                        comparator: None,
                        code: None,
                        printed: Some("120"),
                        display: Some(unit),
                        ucum: Some(unit),
                        printed_flag: None,
                        flag: None,
                        text: None,
                        low: None,
                        high: None,
                        applies: None,
                        basis: None,
                    };
                    let first = input.resolve(&ctx(2025))?;
                    let tied = matches!(kind, "different" | "text");
                    assert_eq!(first.flag.as_deref(), (!tied).then_some("H"), "{resource}");
                    assert_eq!(first.source_code.as_deref(), Some(unit));
                    for legacy in [false, true] {
                        let stored = LabInput {
                            basis: (!legacy).then_some(first.resolved.basis()),
                            high: first.resolved.ref_high(),
                            text: first.text.as_deref(),
                            flag: first.flag.as_deref(),
                            ..input.clone()
                        };
                        for event in [
                            LabEvent::Approve(Approval::Review(&no_edits)),
                            LabEvent::Rederive,
                            LabEvent::Read,
                        ] {
                            let row = LabInput {
                                event,
                                ..stored.clone()
                            };
                            let again = if matches!(event, LabEvent::Read) {
                                row.read(&mut BoundsJudge::default())?
                            } else {
                                row.resolve(&ctx(2025))?
                            };
                            assert_eq!(again.comparable_bounds(), first.comparable_bounds());
                            assert_eq!(again.flag, first.flag);
                            assert_eq!(again.resolved.basis().unit, first.resolved.basis().unit);
                        }
                        let moved = LabInput {
                            event: LabEvent::Approve(Approval::Review(&edits)),
                            ..stored.clone()
                        }
                        .resolve(&ctx(2026))?;
                        let fresh = input.resolve(&ctx(2026))?;
                        assert_eq!(moved.comparable_bounds(), fresh.comparable_bounds());
                        assert_eq!(moved.flag, fresh.flag);
                        if kind == "age" {
                            assert_eq!(moved.flag.as_deref(), Some("N"));
                        }
                        if !tied {
                            let partial = LabInput {
                                event: LabEvent::Approve(Approval::Review(&kept)),
                                low: Some(Decimal::from(4)),
                                text: Some("4 - 100"),
                                ucum: None,
                                display: Some("mmol/L"),
                                ..stored
                            };
                            assert!(
                                matches!(partial.resolve(&ctx(2025)),Err(Error::Invalid(m)) if m.contains("mg/dL"))
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
