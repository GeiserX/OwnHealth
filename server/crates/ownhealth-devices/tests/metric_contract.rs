//! The typed metric contract for device input (devices-02, 18, 47): each metric takes only its own
//! units, an impossible value is reported and never stored, and a night is dated by the offset it ends
//! in. Synthetic data only.

use ownhealth_core::error::Result;
use ownhealth_devices::hae::{Parsed, parse};
use serde_json::{Value, json};

fn one(name: &str, units: &str, item: Value) -> Result<Parsed> {
    parse(&serde_json::to_vec(
        &json!({"data": {"metrics": [{"name": name, "units": units, "data": [item]}]}}),
    )?)
}

fn values(p: &Parsed, metric: &str) -> Vec<f64> {
    p.points.iter().filter(|x| x.metric == metric).map(|x| x.v).collect()
}

#[test]
fn each_metric_takes_only_its_own_units() -> Result<()> {
    let at = "2026-11-02 08:00:00 +0100";
    // pressure in kPa is converted, not stored as 16 mmHg
    let p = one(
        "blood_pressure",
        "kPa",
        json!({"date": at, "systolic": 16.0, "diastolic": 10.7}),
    )?;
    assert!((values(&p, "bp_systolic")[0] - 120.0).abs() < 0.1, "{p:?}");
    assert!((values(&p, "bp_diastolic")[0] - 80.3).abs() < 0.1, "{p:?}");
    let p = one(
        "blood_pressure",
        "mmHg",
        json!({"date": at, "systolic": 118, "diastolic": 76}),
    )?;
    assert_eq!(
        (values(&p, "bp_systolic"), values(&p, "bp_diastolic")),
        (vec![118.0], vec![76.0])
    );
    // a pressure unit we do not know is skipped and reported, never stored as mmHg
    let p = one(
        "blood_pressure",
        "psi",
        json!({"date": at, "systolic": 2.3, "diastolic": 1.5}),
    )?;
    assert!(p.points.is_empty(), "{p:?}");
    assert_eq!(p.skipped.get("unit:blood_pressure"), Some(&1));
    // a rate in hertz is not beats a minute
    let p = one("heart_rate", "Hz", json!({"date": at, "Avg": 1.2}))?;
    assert!(p.points.is_empty(), "{p:?}");
    assert_eq!(p.skipped.get("unit:heart_rate"), Some(&1));
    let p = one("respiratory_rate", "count/min", json!({"date": at, "qty": 14}))?;
    assert_eq!(values(&p, "resp_rate"), vec![14.0]);
    let p = one("vo2_max", "ml/(kg·min)", json!({"date": at, "qty": 41.5}))?;
    assert_eq!(values(&p, "vo2max"), vec![41.5]);
    let p = one("step_count", "km", json!({"date": at, "qty": 3}))?;
    assert_eq!(p.skipped.get("unit:step_count"), Some(&1));
    // the oxygen fraction older app versions send is still read as percent
    let p = one("blood_oxygen_saturation", "%", json!({"date": at, "qty": 0.97}))?;
    assert_eq!(values(&p, "spo2"), vec![97.0]);
    let p = one("blood_oxygen_saturation", "mmHg", json!({"date": at, "qty": 97}))?;
    assert_eq!(p.skipped.get("unit:blood_oxygen_saturation"), Some(&1));
    Ok(())
}

#[test]
fn impossible_values_are_reported_not_stored() -> Result<()> {
    let at = "2026-11-02 08:00:00 +0100";
    let p = one("blood_oxygen_saturation", "%", json!({"date": at, "qty": 150}))?;
    assert!(p.points.is_empty(), "{p:?}");
    assert_eq!(p.skipped.get("invalid:blood_oxygen_saturation"), Some(&1));
    let p = one("heart_rate", "count/min", json!({"date": at, "Avg": -60}))?;
    assert_eq!(p.skipped.get("invalid:heart_rate"), Some(&1));
    let p = one("step_count", "count", json!({"date": at, "qty": -40}))?;
    assert_eq!(p.skipped.get("invalid:step_count"), Some(&1));
    // zero steps is a real hour, a pulse of 230 a real sprint
    let p = one("step_count", "count", json!({"date": at, "qty": 0}))?;
    assert_eq!(values(&p, "steps"), vec![0.0]);
    let p = one("heart_rate", "count/min", json!({"date": at, "Avg": 230}))?;
    assert_eq!(values(&p, "hr"), vec![230.0]);
    let p = one("weight_body_mass", "kg", json!({"date": at, "qty": 1e300}))?;
    assert_eq!(p.skipped.get("invalid:weight_body_mass"), Some(&1));
    Ok(())
}

#[test]
fn a_night_takes_the_offset_it_ends_in() -> Result<()> {
    // a flight east: asleep at 20:00 +00:00, awake at 00:30 +02:00 (22:30 UTC), the next local day
    let p = one(
        "sleep_analysis",
        "hr",
        json!({"date": "2026-01-02 00:00:00 +0200", "totalSleep": 2.5,
            "sleepStart": "2026-01-01 20:00:00 +0000", "sleepEnd": "2026-01-02 00:30:00 +0200",
            "inBed": 2.5, "inBedStart": "2026-01-01 20:00:00 +0000", "inBedEnd": "2026-01-02 00:30:00 +0200"}),
    )?;
    for metric in ["sleep_asleep", "sleep_in_bed"] {
        let x = p.points.iter().find(|x| x.metric == metric);
        assert_eq!(
            x.map(|x| (x.t.to_rfc3339(), x.t_end.map(|e| e.to_rfc3339()), x.tz, x.v)),
            Some((
                "2026-01-01T20:00:00+00:00".into(),
                Some("2026-01-01T22:30:00+00:00".into()),
                120,
                150.0
            )),
            "{metric}"
        );
    }
    // a segment the same way
    let p = one(
        "sleep_analysis",
        "hr",
        json!({"startDate": "2026-01-01 21:00:00 +0000", "endDate": "2026-01-02 00:30:00 +0200", "value": "Core"}),
    )?;
    assert_eq!(p.points.first().map(|x| (x.tz, x.v)), Some((120, 90.0)));
    Ok(())
}

fn libreview(times: &[&str]) -> Vec<u8> {
    let mut s = String::from(
        "Glucose Data,Generated on,04-08-2025 09:00,Generated by,Lucía Rivera\n\
         Device,Serial Number,Device Timestamp,Record Type,Historic Glucose mg/dL,Scan Glucose mg/dL\n",
    );
    for t in times {
        s.push_str(&format!("FreeStyle Libre 3,0B5A1C2D,{t},0,112,\n"));
    }
    s.into_bytes()
}

/// devices-13: a one-day export dated 04/07 is 4 July or 7 April, and nothing in it says which. The
/// import says the order it used instead of reading one silently.
#[test]
fn a_day_and_month_order_nothing_decides_is_reported_as_assumed() -> Result<()> {
    use ownhealth_devices::cgm_csv::parse;
    // 24-hour clock, a tie: read day first, and said so
    let p = parse(&libreview(&["04-07-2025 13:00", "04-07-2025 13:15"]))?;
    assert_eq!(p.assumed_day_first, Some(true));
    // a 12-hour clock: read month first, and said so
    let p = parse(&libreview(&["04-07-2025 01:00 PM", "04-07-2025 01:15 PM"]))?;
    assert_eq!(p.assumed_day_first, Some(false));
    // 05/05 is the same day either way: nothing to say
    let p = parse(&libreview(&["05-05-2025 13:00"]))?;
    assert_eq!(p.assumed_day_first, None);
    // a day above 12 decides it
    let p = parse(&libreview(&["04-07-2025 13:00", "04-13-2025 13:00"]))?;
    assert_eq!(p.assumed_day_first, None);
    Ok(())
}
