//! An upgrade derives the stored lab results again. A result keeps the specimen it was measured in: cells
//! counted in urine sediment never turn into a blood count. All data is made up.

use axum::body::Body;
use http::{Request, StatusCode, header};
use ownhealth::app::start;
use ownhealth_auth::sessions::{COOKIE, create_session};
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::observations::{
    CommitOptions, Committed, EffectivePrecision, EffectiveTiming, ObservationIn, commit_observation,
    supersede_observation,
};
use ownhealth_core::provenance::{SrcIn, SrcRef, create_src};
use ownhealth_core::review::{ReviewItemIn, RouteFact, create_item, route_fact};
use ownhealth_core::testing::TestDb;
use ownhealth_core::{Runtime, jobs};
use ownhealth_normalize::{
    AliasIn, Normalized, RowIn, add_alias, derivation_version, enqueue_outdated, normalize_pdf_row,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

type R = anyhow::Result<()>;

/// One printed line of a report: the heading's specimen, the name, the value, the unit and the range.
type Line = (&'static str, &'static str, &'static str, &'static str, &'static str);

/// Estimated filtration rate, printed without its unit. Its code is of serum, plasma or blood.
const EGFR: Line = ("serum", "Filtrado glomerular (CKD-EPI 2021)", "92", "", "> 90");

const SEDIMENT: [Line; 2] = [
    ("urine", "Leucocitos", "12", "/campo", "0 - 5"),
    ("urine", "Hematíes", "8", "/campo", "0 - 3"),
];

struct Env {
    _db: TestDb,
    _dir: tempfile::TempDir,
    rt: Runtime,
    family: Family,
}

async fn env() -> anyhow::Result<Env> {
    ownhealth::register_lanes();
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let family = create_rivera_family(&mut *db.pool.acquire().await?, "Rivera").await?;
    Ok(Env {
        _db: db,
        _dir: dir,
        rt,
        family,
    })
}

impl Env {
    fn alex(&self) -> Uuid {
        self.family.profile("alex")
    }

    /// The line as the import of a PDF report reads it, one hour after the line before it.
    async fn read(&self, hour: usize, line: Line) -> anyhow::Result<Normalized> {
        let (specimen, name, value, unit, range) = line;
        let at = chrono::DateTime::parse_from_rfc3339(&format!("2026-09-14T{:02}:00:00Z", 6 + hour))?;
        Ok(normalize_pdf_row(
            &mut *self.rt.pool.acquire().await?,
            &RowIn {
                profile_id: self.alex(),
                timing: EffectiveTiming::exact(at),
                printed_name: name,
                printed_value: value,
                printed_unit: Some(unit).filter(|u| !u.is_empty()),
                printed_range: Some(range),
                printed_flag: None,
                lang: "es",
                specimen: Some(specimen),
                provider: None,
                loinc: None,
                method: None,
                document_id: None,
            },
        )
        .await?)
    }

    /// Store the lines as version 1.0.6 did: its derivation version, and no record of how the range was read.
    async fn stored_by_1_0_6(&self, lines: &[Line]) -> R {
        for (hour, line) in lines.iter().enumerate() {
            let mut row = self.read(hour, *line).await?.observation;
            row.derivation_version = "norm-0.1.4+t00000000".into();
            row.ref_basis = None;
            let mut tx = self.rt.pool.begin().await?;
            let src = SrcRef::New(SrcIn::manual(None));
            commit_observation(&mut tx, &row, &src, CommitOptions::new("person")).await?;
            tx.commit().await?;
        }
        Ok(())
    }

    /// What is stored now, in the order of the lines.
    async fn stored(&self) -> anyhow::Result<Vec<Value>> {
        Ok(sqlx::query_scalar(
            "select jsonb_build_object('name', printed_name, 'loinc', loinc, 'group', alias_group, \
             'specimen', specimen, 'unit', unit_ucum, 'canonical', trim_scale(value_canonical)::text, \
             'canonical_unit', unit_canonical, 'low', trim_scale(ref_low)::text, \
             'high', trim_scale(ref_high)::text, 'flag', interpretation) \
             from observation where profile_id = $1 and status = 'current' and superseded_at is null \
             order by effective_at",
        )
        .bind(self.alex())
        .fetch_all(&self.rt.pool)
        .await?)
    }

    /// Start the app as an upgrade does, and run the job it queued for the stored results.
    async fn upgrade(&self) -> R {
        let kinds = ["normalize.rederive".to_string(), "state.rebuild".to_string()];
        start(&self.rt).await?.stop().await;
        let ran = jobs::drain(&self.rt.job_context(), "core", 10, Some(&kinds)).await?;
        anyhow::ensure!(ran >= 1, "the start queued no re-derivation");
        let done: i64 =
            sqlx::query_scalar("select count(*) from job where kind = 'normalize.rederive' and state = 'done'")
                .fetch_one(&self.rt.pool)
                .await?;
        anyhow::ensure!(done == 1, "{done} re-derivations ended well");
        Ok(())
    }

    async fn send(&self, method: &str, uri: &str, body: Option<Value>) -> anyhow::Result<(StatusCode, Value)> {
        let secret = {
            let mut c = self.rt.pool.acquire().await?;
            create_session(&mut c, self.family.user("alex"), None, None, "passkey").await?
        };
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::COOKIE, format!("{COOKIE}={secret}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))?;
        let res = ownhealth_api::router().with_state(self.rt.clone()).oneshot(req).await?;
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
        Ok((status, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
    }

    /// Derive the results of the profile again, as a saved name does. Gives how many changed.
    async fn derive_again(&self) -> anyhow::Result<i64> {
        let mut c = self.rt.pool.acquire().await?;
        Ok(ownhealth_normalize::rederive(&mut c, Some(self.alex()), None).await?)
    }

    /// Every stored result with its code and specimen.
    async fn measured(&self) -> anyhow::Result<Vec<(Value, Value)>> {
        let rows = self.stored().await?;
        Ok(rows
            .iter()
            .map(|r| (r["loinc"].clone(), r["specimen"].clone()))
            .collect())
    }

    /// Save `name` for the white cells of a urine sediment, and derive nothing yet.
    async fn saved_as_urine_cells(&self, name: &str) -> R {
        let alias = AliasIn {
            household_id: self.family.household_id,
            profile_id: Some(self.alex()),
            alias: name,
            alias_group: "urine_wbc_hpf",
            lang: Some("es"),
            ..AliasIn::default()
        };
        add_alias(&mut *self.rt.pool.acquire().await?, &alias).await?;
        Ok(())
    }

    /// A white cell count of blood that an earlier version stored with the specimen of the urine card a person
    /// had corrected. Nothing but the specimen speaks of urine.
    async fn blood_count_with_a_urine_specimen(&self) -> R {
        let line = ("blood", "Leucocitos", "15", "x10^3/µL", "4 - 11");
        let mut row = self.read(0, line).await?.observation;
        anyhow::ensure!(row.loinc.as_deref() == Some("6690-2"), "{row:?}");
        row.specimen = Some("Urine sed".into());
        row.derivation_version = "norm-0.1.10+t00000000".into();
        let mut tx = self.rt.pool.begin().await?;
        let src = SrcRef::New(SrcIn::manual(None));
        commit_observation(&mut tx, &row, &src, CommitOptions::new("person")).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Correct the value of the only stored result, and say nothing of its code.
    async fn corrected(&self, name: &str, value: &str, unit: Option<&str>) -> anyhow::Result<Vec<Value>> {
        let id: Uuid = sqlx::query_scalar(
            "select id from observation where profile_id = $1 and status = 'current' and superseded_at is null",
        )
        .bind(self.alex())
        .fetch_one(&self.rt.pool)
        .await?;
        let body = json!({"name": name, "value": value, "unit": unit, "date": "2026-09-14", "corrects": id,
                          "reason": "typo"});
        let (s, v) = self
            .send("POST", "/profiles/alex/manual-observations", Some(body))
            .await?;
        anyhow::ensure!(s == StatusCode::CREATED, "{s} {v}");
        self.stored().await
    }

    /// What the app tells of white cells in blood: how many results it lists, and its alerts.
    async fn told_of_white_cells(&self) -> anyhow::Result<(usize, Vec<Value>)> {
        let (s, list) = self
            .send("GET", "/profiles/alex/observations?alias_group=wbc", None)
            .await?;
        anyhow::ensure!(s == StatusCode::OK, "{list}");
        let listed = list["items"].as_array().map_or(0, Vec::len);
        let day = chrono::NaiveDate::from_ymd_opt(2026, 9, 15).ok_or_else(|| anyhow::anyhow!("date"))?;
        let mut c = self.rt.pool.acquire().await?;
        let state = ownhealth_rules::build_state(&mut c, self.alex(), day, None).await?;
        let flags = state["flags"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("no flags: {state}"))?;
        Ok((
            listed,
            flags
                .iter()
                .filter(|f| f["group"] == "wbc")
                .map(|f| f["group"].clone())
                .collect(),
        ))
    }

    /// Hold a line of white cells in urine in review as a card, and give the id of the card.
    async fn held(&self, line: Line) -> anyhow::Result<Uuid> {
        let row = self.read(0, line).await?.observation;
        assert_eq!(
            (row.loinc.as_deref(), row.specimen.as_deref()),
            (Some("5821-4"), Some("Urine sed")),
            "as the card shows it"
        );
        self.card(line).await
    }

    /// Hold the line in review as a card, and give the id of the card.
    async fn card(&self, line: Line) -> anyhow::Result<Uuid> {
        let n = self.read(0, line).await?;
        let mut tx = self.rt.pool.begin().await?;
        let src = SrcIn::manual(None);
        let fact = RouteFact::new(
            &n.observation,
            EffectivePrecision::Unspecified,
            &src,
            &n.checks,
            0.5,
            "structured_valid",
            "matched",
        );
        let held = route_fact(&mut tx, fact).await?;
        tx.commit().await?;
        held.review_item_id
            .ok_or_else(|| anyhow::anyhow!("not held: {}", held.state))
    }

    /// Accept the card of the line with `edits`, and give the code and specimen it is stored with.
    async fn accepted(&self, line: Line, edits: Option<Value>) -> anyhow::Result<Vec<(Value, Value)>> {
        let item = self.held(line).await?;
        let body = edits.map_or_else(|| json!({}), |e| json!({ "edits": e }));
        let (s, v) = self.send("POST", &format!("/review/{item}/accept"), Some(body)).await?;
        anyhow::ensure!(s == StatusCode::OK, "{s} {v}");
        self.measured().await
    }
}

/// White and red cells counted per field of urine sediment, as a report prints them under the urine heading.
#[tokio::test]
async fn an_upgrade_keeps_cells_counted_in_urine_sediment() -> R {
    let e = env().await?;
    e.stored_by_1_0_6(&SEDIMENT).await?;
    let before = e.stored().await?;
    assert_eq!(
        before,
        vec![
            json!({"name": "Leucocitos", "loinc": "5821-4", "group": "urine_wbc_hpf", "specimen": "Urine sed",
                   "unit": "/[HPF]", "canonical": "12", "canonical_unit": "/[HPF]", "low": "0", "high": "5", "flag": "H"}),
            json!({"name": "Hematíes", "loinc": "13945-1", "group": "urine_rbc_hpf", "specimen": "Urine sed",
                   "unit": "/[HPF]", "canonical": "8", "canonical_unit": "/[HPF]", "low": "0", "high": "3", "flag": "H"}),
        ],
        "as 1.0.6 stored them"
    );
    e.upgrade().await?;
    assert_eq!(e.stored().await?, before);
    Ok(())
}

/// A count per microlitre that a person accepted under the urine heading has no value on the scale of a field,
/// but it has one on the scale of a blood count.
#[tokio::test]
async fn an_upgrade_keeps_cells_counted_per_volume_of_urine() -> R {
    let e = env().await?;
    e.stored_by_1_0_6(&[("urine", "Leucocitos", "250", "/µL", "0 - 25")])
        .await?;
    let before = e.stored().await?;
    assert_eq!(
        (&before[0]["loinc"], &before[0]["canonical"]),
        (&json!("5821-4"), &Value::Null),
        "as 1.0.6 stored it"
    );
    e.upgrade().await?;
    assert_eq!(e.stored().await?, before);
    Ok(())
}

/// Every other specimen of the code table, known by name or not, keeps its code, value, range and flag.
#[tokio::test]
async fn an_upgrade_keeps_the_results_of_every_other_specimen() -> R {
    let e = env().await?;
    let lines = [
        ("blood", "Leucocitos", "6", "x10^3/µL", "4 - 11"),
        ("serum", "Ferritina", "500", "ng/mL", "30 - 400"),
        ("urine", "Creatinina", "120", "mg/dL", "40 - 300"),
        ("blood", "pCO2 arterial", "40", "mmHg", "35 - 45"),
        ("blood", "VCM", "90", "fL", "80 - 100"),
        (
            "serum",
            "Filtrado glomerular (CKD-EPI 2021)",
            "92",
            "mL/min/1.73m2",
            "> 90",
        ),
        ("urine", "Aclaramiento de creatinina", "100", "mL/min", "90 - 140"),
        ("serum", "Fibrinógeno", "300", "mg/dL", "200 - 400"),
        ("serum", "Amonio", "30", "µmol/L", "10 - 50"),
    ];
    e.stored_by_1_0_6(&lines).await?;
    let before = e.stored().await?;
    let of = |k: &str| before.iter().map(|r| r[k].clone()).collect::<Vec<_>>();
    assert_eq!(
        of("specimen"),
        [
            "Bld",
            "Ser/Plas",
            "Urine",
            "BldA",
            "RBC",
            "Ser/Plas/Bld",
            "Urine+Ser/Plas",
            "PPP",
            "Plas"
        ]
        .map(|s| json!(s))
    );
    assert!(of("canonical").iter().all(|v| v.is_string()), "{before:?}");
    e.upgrade().await?;
    assert_eq!(e.stored().await?, before);
    Ok(())
}

/// The list of white cell counts and the alerts of the blood count hold nothing of a urine test.
#[tokio::test]
async fn an_upgrade_raises_no_blood_count_alert_from_a_urine_test() -> R {
    let e = env().await?;
    e.stored_by_1_0_6(&SEDIMENT).await?;
    assert_eq!(e.told_of_white_cells().await?, (0, vec![]), "before the upgrade");
    e.upgrade().await?;
    assert_eq!(e.told_of_white_cells().await?, (0, vec![]));
    Ok(())
}

/// The same question finds a white cell count that was measured in blood, before and after the upgrade.
#[tokio::test]
async fn a_high_white_cell_count_in_blood_raises_its_alert() -> R {
    let e = env().await?;
    e.stored_by_1_0_6(&[("blood", "Leucocitos", "15", "x10^3/µL", "4 - 11")])
        .await?;
    let found = (1, vec![json!("wbc")]);
    assert_eq!(e.told_of_white_cells().await?, found);
    e.upgrade().await?;
    assert_eq!(e.told_of_white_cells().await?, found);
    Ok(())
}

/// A new name saved for another test derives every result of the profile again, with no upgrade.
#[tokio::test]
async fn a_name_saved_for_another_test_keeps_cells_counted_in_urine_sediment() -> R {
    let e = env().await?;
    e.stored_by_1_0_6(&SEDIMENT).await?;
    let before = e.stored().await?;
    let name = json!({"profile": "alex", "alias": "Ferr. sintetica", "alias_group": "ferritin", "lang": "es"});
    let (s, v) = e.send("POST", "/aliases", Some(name)).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(e.stored().await?, before, "{v}");
    Ok(())
}

/// The card shows a urine test, and accepting it as it stands stores a urine test.
#[tokio::test]
async fn an_accepted_card_of_a_urine_sediment_stores_a_urine_test() -> R {
    let e = env().await?;
    assert_eq!(
        e.accepted(SEDIMENT[0], None).await?,
        vec![(json!("5821-4"), json!("Urine sed"))]
    );
    Ok(())
}

/// So does accepting it with a corrected value.
#[tokio::test]
async fn a_corrected_card_of_a_urine_sediment_stores_a_urine_test() -> R {
    let e = env().await?;
    let edits = json!({"printed_value": "15", "value_num": "15"});
    assert_eq!(
        e.accepted(SEDIMENT[0], Some(edits)).await?,
        vec![(json!("5821-4"), json!("Urine sed"))]
    );
    Ok(())
}

/// Another name for white cells does not say blood, so the card stays a urine test.
#[tokio::test]
async fn a_card_with_another_name_for_white_cells_stays_a_urine_test() -> R {
    let e = env().await?;
    let edits = json!({"printed_name": "Glóbulos blancos"});
    assert_eq!(
        e.accepted(SEDIMENT[0], Some(edits)).await?,
        vec![(json!("5821-4"), json!("Urine sed"))]
    );
    Ok(())
}

/// A code of another urine test that a person types for white cells is refused, as before.
#[tokio::test]
async fn a_typed_code_that_the_name_does_not_give_is_refused() -> R {
    let e = env().await?;
    let item = e.held(SEDIMENT[0]).await?;
    let body = json!({"edits": {"loinc": "13945-1"}});
    let (s, v) = e.send("POST", &format!("/review/{item}/accept"), Some(body)).await?;
    assert!(s.is_client_error(), "{s} {v}");
    assert_eq!(e.stored().await?, Vec::<Value>::new());
    Ok(())
}

/// A person who picks the white cells of blood on a card gets a blood count, as before.
#[tokio::test]
async fn a_blood_count_that_a_person_picks_on_a_card_is_stored() -> R {
    for edits in [
        json!({"alias_group": "wbc"}),
        json!({"alias_group": "wbc", "loinc": "6690-2"}),
    ] {
        let e = env().await?;
        let line = ("urine", "Leucocitos", "15", "x10^3/µL", "4 - 11");
        e.accepted(line, Some(edits.clone())).await?;
        let now = e.stored().await?;
        assert_eq!(
            json!([now[0]["loinc"], now[0]["group"]]),
            json!(["6690-2", "wbc"]),
            "{edits}"
        );
    }
    Ok(())
}

/// A blood count under a urine heading: a person gives its card a name that says blood. The result is a blood count
/// with the printed limits, and its alert stays when the results are derived again.
#[tokio::test]
async fn a_card_renamed_to_a_blood_count_raises_its_alert() -> R {
    for name in ["Leucocitos en sangre", "Leucocitos, sangre", "WBC - blood"] {
        let e = env().await?;
        let line = ("urine", "Leucocitos", "15", "x10^3/µL", "4 - 11");
        let edits = json!({ "printed_name": name });
        e.accepted(line, Some(edits)).await?;
        let before = e.stored().await?;
        assert_eq!(
            before
                .iter()
                .map(|r| json!([r["loinc"], r["low"], r["high"], r["flag"]]))
                .collect::<Vec<_>>(),
            [json!(["6690-2", "4", "11", "H"])],
            "{name}"
        );
        let told = (1, vec![json!("wbc")]);
        assert_eq!(e.told_of_white_cells().await?, told, "{name}");
        assert_eq!(e.derive_again().await?, 0, "{name}");
        assert_eq!(e.stored().await?, before, "{name}");
        assert_eq!(e.told_of_white_cells().await?, told, "{name}");
    }
    Ok(())
}

/// A name saved for a blood test, and only for results of urine, does not reach a card of urine sediment, as before.
#[tokio::test]
async fn a_name_saved_for_urine_results_leaves_a_card_of_a_urine_sediment() -> R {
    let e = env().await?;
    let name = "Células sintéticas";
    e.saved_as_urine_cells(name).await?;
    let item = e.held(("urine", name, "250", "/µL", "0 - 25")).await?;
    let saved = AliasIn {
        household_id: e.family.household_id,
        profile_id: Some(e.alex()),
        alias: name,
        alias_group: "neutrophils_abs",
        lang: Some("es"),
        specimen: Some("Urine"),
        ..AliasIn::default()
    };
    add_alias(&mut *e.rt.pool.acquire().await?, &saved).await?;
    let (s, v) = e
        .send("POST", &format!("/review/{item}/accept"), Some(json!({})))
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(e.measured().await?, vec![(json!("5821-4"), json!("Urine sed"))]);
    Ok(())
}

/// A later edition of the report prints another value: accepting it stores a urine test.
#[tokio::test]
async fn an_amended_report_of_a_urine_sediment_stores_a_urine_test() -> R {
    let e = env().await?;
    e.stored_by_1_0_6(&SEDIMENT[..1]).await?;
    let old: Uuid = sqlx::query_scalar("select id from observation where profile_id = $1")
        .bind(e.alex())
        .fetch_one(&e.rt.pool)
        .await?;
    let amended = ("urine", "Leucocitos", "14", "/campo", "0 - 5");
    let card = ReviewItemIn {
        kind: "amended_report".into(),
        household_id: Some(e.family.household_id),
        profile_id: Some(e.alex()),
        payload: json!({
            "observation": serde_json::to_value(&e.read(0, amended).await?.observation)?,
            "src": serde_json::to_value(SrcIn::manual(None))?,
            "checks": [],
            "old_observation_id": old.to_string(),
            "provisional": false,
        }),
        reasons: vec!["amended_value".into()],
        observation_id: Some(old),
        ..ReviewItemIn::default()
    };
    let item = create_item(&mut *e.rt.pool.acquire().await?, &card).await?;
    let (s, v) = e
        .send("POST", &format!("/review/{item}/accept"), Some(json!({})))
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let now = e.stored().await?;
    assert_eq!(
        (now.len(), &now[0]["loinc"], &now[0]["canonical"]),
        (1, &json!("5821-4"), &json!("14"))
    );
    Ok(())
}

/// A corrected sex derives every result of the profile again.
#[tokio::test]
async fn a_corrected_sex_keeps_cells_counted_in_urine_sediment() -> R {
    let e = env().await?;
    e.stored_by_1_0_6(&SEDIMENT).await?;
    let before = e.stored().await?;
    let mut tx = e.rt.pool.begin().await?;
    sqlx::query(
        "update profile set sex_at_birth = case when sex_at_birth = 'male' then 'female' else 'male' end where id = $1",
    )
    .bind(e.alex())
    .execute(&mut *tx)
    .await?;
    jobs::enqueue_rederivation(&mut tx, e.alex()).await?;
    tx.commit().await?;
    let kinds = ["normalize.rederive".to_string()];
    assert_eq!(jobs::drain(&e.rt.job_context(), "core", 10, Some(&kinds)).await?, 1);
    assert_eq!(e.stored().await?, before);
    Ok(())
}

/// A card that waits for a decision is derived again too, and it stays a urine test.
#[tokio::test]
async fn a_waiting_card_of_a_urine_sediment_keeps_its_code() -> R {
    let e = env().await?;
    let item = e.held(SEDIMENT[0]).await?;
    let marked = sqlx::query("update review_item set payload = payload || '{\"archive_pdf\": true}' where id = $1")
        .bind(item)
        .execute(&e.rt.pool)
        .await?;
    assert_eq!(marked.rows_affected(), 1);
    e.derive_again().await?;
    let code: Option<String> =
        sqlx::query_scalar("select payload #>> '{observation,loinc}' from review_item where id = $1")
            .bind(item)
            .fetch_one(&e.rt.pool)
            .await?;
    assert_eq!(code.as_deref(), Some("5821-4"));
    Ok(())
}

/// A result of urine sediment without a code gets no blood count when the results are derived again.
#[tokio::test]
async fn a_urine_sediment_without_a_code_stays_without_one() -> R {
    let e = env().await?;
    let mut row = e.read(0, SEDIMENT[0]).await?.observation;
    row.loinc = None;
    row.alias_group = "leucocitos".into();
    (row.value_canonical, row.unit_canonical) = (None, None);
    let mut tx = e.rt.pool.begin().await?;
    let src = SrcRef::New(SrcIn::manual(None));
    commit_observation(&mut tx, &row, &src, CommitOptions::new("person")).await?;
    tx.commit().await?;
    let before = e.stored().await?;
    e.derive_again().await?;
    assert_eq!(e.stored().await?, before);
    assert_eq!(e.measured().await?, vec![(Value::Null, json!("Urine sed"))]);
    Ok(())
}

/// A correct blood count that carries the specimen of a urine card never turns into a urine test, and its alert
/// stays.
#[tokio::test]
async fn an_upgrade_keeps_a_blood_count_that_carries_a_urine_specimen() -> R {
    let e = env().await?;
    e.blood_count_with_a_urine_specimen().await?;
    let (before, told) = (e.stored().await?, e.told_of_white_cells().await?);
    assert_eq!(told, (1, vec![json!("wbc")]));
    e.upgrade().await?;
    assert_eq!(e.stored().await?, before);
    assert_eq!(e.told_of_white_cells().await?, told);
    Ok(())
}

/// Nor does a correction of its value turn it.
#[tokio::test]
async fn a_corrected_blood_count_that_carries_a_urine_specimen_stays_a_blood_count() -> R {
    let e = env().await?;
    e.blood_count_with_a_urine_specimen().await?;
    let after = e.corrected("Leucocitos", "16", Some("x10^3/µL")).await?;
    assert_eq!(
        (
            &after[0]["loinc"],
            &after[0]["group"],
            &after[0]["canonical"],
            &after[0]["specimen"]
        ),
        (&json!("6690-2"), &json!("wbc"), &json!("16"), &json!("Bld"))
    );
    Ok(())
}

/// Code, specimen, limits and flag of each stored result.
fn judged(rows: &[Value]) -> Vec<Value> {
    rows.iter()
        .map(|r| json!([r["loinc"], r["specimen"], r["low"], r["high"], r["flag"]]))
        .collect()
}

/// A correct blood count that carries the specimen of a urine card stays one under another name for white cells,
/// and its alert stays.
#[tokio::test]
async fn a_renamed_blood_count_that_carries_a_urine_specimen_stays_a_blood_count() -> R {
    for name in ["Glóbulos blancos", "WBC"] {
        let e = env().await?;
        e.blood_count_with_a_urine_specimen().await?;
        let told = e.told_of_white_cells().await?;
        let after = e.corrected(name, "15", Some("x10^3/µL")).await?;
        assert_eq!(judged(&after), [json!(["6690-2", "Bld", "4", "11", "H"])], "{name}");
        assert_eq!(after[0]["canonical"], "15", "{name}");
        assert_eq!(e.told_of_white_cells().await?, told, "{name}");
    }
    Ok(())
}

/// A correction that sends no code derives one, in the specimen the result was measured in.
#[tokio::test]
async fn a_correction_without_a_code_keeps_cells_counted_in_urine_sediment() -> R {
    let e = env().await?;
    e.stored_by_1_0_6(&SEDIMENT[..1]).await?;
    let after = e.corrected("Leucocitos", "15", Some("/campo")).await?;
    assert_eq!(
        (&after[0]["loinc"], &after[0]["specimen"], &after[0]["canonical"]),
        (&json!("5821-4"), &json!("Urine sed"), &json!("15"))
    );
    Ok(())
}

/// Nor does another name for white cells, which does not say blood.
#[tokio::test]
async fn a_result_with_another_name_for_white_cells_stays_a_urine_test() -> R {
    let e = env().await?;
    e.stored_by_1_0_6(&SEDIMENT[..1]).await?;
    let after = e.corrected("Glóbulos blancos", "12", Some("/campo")).await?;
    assert_eq!(judged(&after), [json!(["5821-4", "Urine sed", "0", "5", "H"])]);
    Ok(())
}

/// The specimen of an estimated filtration rate is serum, plasma or blood: a name saved for a urine test never
/// moves the result there.
#[tokio::test]
async fn a_saved_name_never_takes_a_result_out_of_its_specimen() -> R {
    let e = env().await?;
    e.stored_by_1_0_6(&[EGFR]).await?;
    let before = e.stored().await?;
    assert_eq!(
        (&before[0]["loinc"], &before[0]["specimen"]),
        (&json!("98979-8"), &json!("Ser/Plas/Bld"))
    );
    e.saved_as_urine_cells(EGFR.1).await?;
    e.derive_again().await?;
    assert_eq!(e.stored().await?, before);
    Ok(())
}

/// Nor does a correction that sends no code.
#[tokio::test]
async fn a_correction_without_a_code_never_takes_a_result_out_of_its_specimen() -> R {
    let e = env().await?;
    e.stored_by_1_0_6(&[EGFR]).await?;
    let before = e.stored().await?;
    e.saved_as_urine_cells(EGFR.1).await?;
    let after = e.corrected(EGFR.1, "93", None).await?;
    // no unit is printed, so there is no value in the standard unit, and no such unit stands alone
    for field in ["unit", "canonical", "canonical_unit"] {
        assert_eq!(after[0][field], before[0][field], "{field}");
    }
    assert_eq!(
        (&after[0]["loinc"], &after[0]["group"], &after[0]["specimen"]),
        (&json!("98979-8"), &json!("egfr"), &json!("Ser/Plas/Bld"))
    );
    Ok(())
}

/// A name saved for whole blood is compared with the stored specimen as before: it does not reach a result of
/// arterial blood, which was not measured under it.
#[tokio::test]
async fn a_name_saved_for_whole_blood_leaves_an_arterial_result() -> R {
    let e = env().await?;
    e.stored_by_1_0_6(&[("blood", "pCO2 arterial", "40", "mmHg", "35 - 45")])
        .await?;
    let before = e.stored().await?;
    assert_eq!(
        (&before[0]["group"], &before[0]["specimen"]),
        (&json!("pco2_arterial"), &json!("BldA"))
    );
    let name = json!({"profile": "alex", "alias": "pCO2 arterial", "alias_group": "po2_arterial", "specimen": "Bld"});
    let (s, v) = e.send("POST", "/aliases", Some(name)).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(e.stored().await?, before, "{v}");
    Ok(())
}

// ---- results that an earlier version had turned into a blood count already

/// White cells on the scale of a blood count.
const BLOOD: Line = ("blood", "Leucocitos", "6.5", "x10^3/µL", "4 - 11");

/// Why an earlier version replaced a result it derived again.
const DERIVED_AGAIN: &str = "rederive norm-0.1.10+t00000000";

/// A result of urine sediment and the blood count that an earlier version made of it.
struct Turned {
    row: ObservationIn,
    urine: Uuid,
    blood: Uuid,
}

/// `row` under the code of a blood count, as an earlier version derived it again: nothing else changes, and a count
/// per field has no value on the scale of blood.
fn as_blood(row: &ObservationIn) -> ObservationIn {
    let (code, group) = match row.loinc.as_deref() {
        Some("13945-1") => ("789-8", "rbc"),
        _ => ("6690-2", "wbc"),
    };
    ObservationIn {
        loinc: Some(code.into()),
        alias_group: group.into(),
        value_canonical: None,
        unit_canonical: None,
        ..row.clone()
    }
}

/// A person chose the test of `row`.
fn pin(row: &mut ObservationIn) {
    if let Some(basis) = row.ref_basis.as_mut() {
        basis.keep_identity = true;
    }
}

impl Env {
    async fn store(&self, row: &ObservationIn) -> anyhow::Result<Committed> {
        let mut tx = self.rt.pool.begin().await?;
        let src = SrcRef::New(SrcIn::manual(None));
        let stored = commit_observation(&mut tx, row, &src, CommitOptions::new("person")).await?;
        tx.commit().await?;
        Ok(stored)
    }

    async fn replace(&self, old: Uuid, row: &ObservationIn, src: SrcRef, reason: &str) -> anyhow::Result<Uuid> {
        let mut tx = self.rt.pool.begin().await?;
        let new = supersede_observation(&mut tx, old, row, &src, "person", reason, None).await?;
        tx.commit().await?;
        Ok(new.id)
    }

    /// Store the line as a urine test, then as the blood count that an earlier version made of it, edited by `change`.
    async fn turned(&self, hour: usize, line: Line, change: fn(&mut ObservationIn)) -> anyhow::Result<Turned> {
        let row = self.read(hour, line).await?.observation;
        let first = self.store(&row).await?;
        let mut blood = as_blood(&row);
        change(&mut blood);
        let blood = self
            .replace(first.id, &blood, SrcRef::Id(first.src_id), DERIVED_AGAIN)
            .await?;
        Ok(Turned {
            row,
            urine: first.id,
            blood,
        })
    }

    /// A blood count that carries the specimen of urine sediment, with no earlier version, edited by `change`.
    async fn suspicious(&self, hour: usize, line: Line, change: fn(&mut ObservationIn)) -> anyhow::Result<Uuid> {
        let mut row = self.read(hour, line).await?.observation;
        if row.loinc.as_deref() != Some("6690-2") {
            row = as_blood(&row);
        }
        row.specimen = Some("Urine sed".into());
        change(&mut row);
        Ok(self.store(&row).await?.id)
    }

    /// The live results, in the order of the lines.
    async fn live(&self) -> anyhow::Result<Vec<Uuid>> {
        Ok(sqlx::query_scalar(
            "select id from observation where profile_id = $1 and status = 'current' and superseded_at is null \
             order by effective_at",
        )
        .bind(self.alex())
        .fetch_all(&self.rt.pool)
        .await?)
    }

    /// The codes of the live results, in the order of the lines.
    async fn codes(&self) -> anyhow::Result<Vec<Value>> {
        Ok(self.stored().await?.iter().map(|r| r["loinc"].clone()).collect())
    }

    async fn count(&self, sql: &'static str) -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar(sql).fetch_one(&self.rt.pool).await?)
    }

    /// How many versions of results are stored, for every profile.
    async fn versions(&self) -> anyhow::Result<i64> {
        self.count("select count(*) from observation").await
    }

    /// The results that the notices name for `reason`, as often as they name them.
    async fn named(&self, reason: &str) -> anyhow::Result<Vec<Uuid>> {
        Ok(sqlx::query_scalar(
            "select (h->>'old')::uuid from review_item ri cross join lateral jsonb_array_elements( \
               case when jsonb_typeof(ri.payload->'held') = 'array' then ri.payload->'held' else '[]'::jsonb end) h \
             join observation o on o.id::text = h->>'old' \
             where ri.kind = 'rederive_diff' and ri.profile_id = $1 and h->>'reason' = $2 order by o.effective_at",
        )
        .bind(self.alex())
        .bind(reason)
        .fetch_all(&self.rt.pool)
        .await?)
    }

    async fn link(&self, src: &SrcIn, results: &[Uuid]) -> R {
        let mut tx = self.rt.pool.begin().await?;
        let src = create_src(&mut tx, src).await?;
        for id in results {
            sqlx::query("insert into observation_link (observation_id, src_id) values ($1, $2)")
                .bind(id)
                .bind(&src)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Two turned results: a person linked the first source to the blood count, and the second to the urine test before
    /// it, which the blood count took over. Only the second result is repaired, and the first is named.
    async fn linked_since_the_damage_or_before(&self, [since, before]: [SrcIn; 2]) -> R {
        let taken = self.turned(0, SEDIMENT[0], |_| ()).await?;
        let repaired = self.turned(1, SEDIMENT[0], |_| ()).await?;
        self.link(&since, &[taken.blood]).await?;
        self.link(&before, &[repaired.urine, repaired.blood]).await?;
        assert_eq!(self.derive_again().await?, 1);
        assert_eq!(self.codes().await?, ["6690-2", "5821-4"]);
        assert_eq!(self.named("specimen").await?, [taken.blood]);
        Ok(())
    }

    /// How many re-derivations a start of the app queues.
    async fn start_queues(&self) -> anyhow::Result<u64> {
        Ok(enqueue_outdated(&mut *self.rt.pool.acquire().await?).await?)
    }

    /// A notice of this version, for `profile`, with this list of held results.
    async fn notice(&self, profile: Uuid, held: Value) -> R {
        let item = ReviewItemIn {
            kind: "rederive_diff".into(),
            household_id: Some(self.family.household_id),
            profile_id: Some(profile),
            payload: json!({"derivation_version": derivation_version(), "rows": [], "held": held}),
            ..ReviewItemIn::default()
        };
        create_item(&mut *self.rt.pool.acquire().await?, &item).await?;
        Ok(())
    }

    async fn born(&self, day: &str) -> R {
        sqlx::query("update profile set birth_date = $2::text::date where id = $1")
            .bind(self.alex())
            .bind(day)
            .execute(&self.rt.pool)
            .await?;
        Ok(())
    }
}

/// The history shows that the app alone made the blood counts: they get their urine test, unit, value and specimen
/// back, whatever specimen they carry now. The blood count stays in the history, and the notice has both codes.
#[tokio::test]
async fn cells_that_an_earlier_version_turned_get_their_urine_test_back() -> R {
    let e = env().await?;
    let turned = [
        e.turned(0, SEDIMENT[0], |_| ()).await?,
        e.turned(1, SEDIMENT[1], |_| ()).await?,
        e.turned(2, SEDIMENT[0], |row| row.specimen = None).await?,
        e.turned(3, SEDIMENT[0], |row| {
            row.specimen = Some("Bld".into());
            if let Some(basis) = row.ref_basis.as_mut() {
                basis.method_derived = true;
            }
        })
        .await?,
    ];
    assert_eq!(e.derive_again().await?, 4);
    let now = e.stored().await?;
    for (row, turned) in now.iter().zip(&turned) {
        assert_eq!(
            json!([
                row["loinc"],
                row["group"],
                row["specimen"],
                row["unit"],
                row["canonical_unit"],
                row["flag"]
            ]),
            json!([
                turned.row.loinc,
                turned.row.alias_group,
                "Urine sed",
                "/[HPF]",
                "/[HPF]",
                "H"
            ])
        );
        assert_eq!(row["canonical"], json!(turned.row.printed_value));
    }
    let blood: Vec<(String, String)> =
        sqlx::query_as("select status, loinc from observation where id = any($1) order by effective_at")
            .bind(turned.iter().map(|t| t.blood).collect::<Vec<_>>())
            .fetch_all(&e.rt.pool)
            .await?;
    let kept = |code: &str| ("superseded".to_string(), code.to_string());
    assert_eq!(blood, [kept("6690-2"), kept("789-8"), kept("6690-2"), kept("6690-2")]);
    let notice: Value = sqlx::query_scalar("select payload from review_item where kind = 'rederive_diff'")
        .fetch_one(&e.rt.pool)
        .await?;
    let told = |k: &str| {
        let rows = notice["rows"].as_array().into_iter().flatten();
        rows.map(|r| r["changed"][k].clone()).collect::<Vec<_>>()
    };
    let (white, red) = (json!(["6690-2", "5821-4"]), json!(["789-8", "13945-1"]));
    assert_eq!(told("loinc"), [white.clone(), red, white.clone(), white]);
    assert_eq!(told("alias_group")[1], json!(["rbc", "urine_rbc_hpf"]));
    let specimen = [
        Value::Null,
        Value::Null,
        json!([null, "Urine sed"]),
        json!(["Bld", "Urine sed"]),
    ];
    assert_eq!(told("specimen"), specimen);
    assert_eq!(notice.get("held"), None, "{notice}");
    assert_eq!(e.derive_again().await?, 0);
    assert_eq!(e.stored().await?, now);
    Ok(())
}

/// A name that the household saved for the blood count does not hold them back, now or later.
#[tokio::test]
async fn a_name_saved_for_blood_leaves_the_repaired_cells_a_urine_test() -> R {
    let e = env().await?;
    e.turned(0, SEDIMENT[0], |_| ()).await?;
    e.turned(1, SEDIMENT[0], |row| row.specimen = None).await?;
    let alias = AliasIn {
        household_id: e.family.household_id,
        profile_id: Some(e.alex()),
        alias: "Leucocitos",
        alias_group: "wbc",
        lang: Some("es"),
        ..AliasIn::default()
    };
    add_alias(&mut *e.rt.pool.acquire().await?, &alias).await?;
    assert_eq!(e.derive_again().await?, 2);
    assert_eq!(e.codes().await?, ["5821-4", "5821-4"]);
    assert_eq!(e.derive_again().await?, 0);
    Ok(())
}

/// The alert of a blood count that came from the wrong code is gone with it, and the daily state is built again.
#[tokio::test]
async fn the_alert_of_a_blood_count_made_from_urine_goes() -> R {
    let e = env().await?;
    e.turned(0, SEDIMENT[0], |_| ()).await?;
    assert_eq!(e.told_of_white_cells().await?, (1, vec![json!("wbc")]), "before");
    e.derive_again().await?;
    assert_eq!(e.told_of_white_cells().await?, (0, vec![]));
    let rebuilds = "select count(*) from job where kind = 'state.rebuild' and state = 'queued'";
    assert_eq!(e.count(rebuilds).await?, 1);
    Ok(())
}

/// A blood count that a person entered over the urine test has a source of its own. It stays, whatever reason the
/// person typed, and is named for a check.
#[tokio::test]
async fn a_blood_count_that_a_person_entered_over_a_urine_test_stays() -> R {
    let e = env().await?;
    let mut entered = Vec::new();
    for (hour, reason) in ["typo", "rederive norm-0.1.4"].into_iter().enumerate() {
        let row = e.read(hour, SEDIMENT[0]).await?.observation;
        let first = e.store(&row).await?;
        let src = SrcRef::New(SrcIn::manual(Some(e.family.user("alex"))));
        entered.push(e.replace(first.id, &as_blood(&row), src, reason).await?);
    }
    assert_eq!(e.derive_again().await?, 0);
    assert_eq!(e.live().await?, entered);
    assert_eq!(e.codes().await?, ["6690-2", "6690-2"]);
    assert_eq!(e.named("specimen").await?, entered);
    Ok(())
}

/// Without an earlier urine test nothing proves the damage. The result keeps its code, its unit and its value byte
/// for byte, also beside a name saved for urine, and is named. Only its range and flag follow the profile.
#[tokio::test]
async fn a_blood_count_without_that_proof_stays_and_is_named() -> R {
    let e = env().await?;
    let banded = (
        "urine",
        "Leucocitos",
        "12",
        "/campo",
        "18-49 años: 0-5; 50-99 años: 0-15",
    );
    let valued: fn(&mut ObservationIn) = |row| {
        row.value_canonical = row.value_num;
        row.unit_canonical = Some("10*3/uL".into());
    };
    let named = [
        e.suspicious(0, banded, valued).await?,
        e.suspicious(1, banded, |row| {
            row.specimen = None;
            row.value_canonical = row.value_num;
            row.unit_canonical = Some("10*3/uL".into());
        })
        .await?,
    ];
    e.saved_as_urine_cells("Leucocitos").await?;
    let before = e.stored().await?;
    assert_eq!(
        json!([
            before[0]["loinc"],
            before[0]["canonical"],
            before[0]["high"],
            before[0]["flag"]
        ]),
        json!(["6690-2", "12", "5", "H"])
    );
    assert_eq!(e.derive_again().await?, 0);
    assert_eq!(e.stored().await?, before);
    assert_eq!(e.named("specimen").await?, named);
    e.born("1960-01-01").await?;
    assert_eq!(e.derive_again().await?, 2);
    let mut older = before;
    for row in &mut older {
        row["high"] = json!("15");
        row["flag"] = json!("N");
    }
    assert_eq!(e.stored().await?, older);
    assert_eq!(e.named("specimen").await?, named, "named once, under its first id");
    Ok(())
}

/// A test that a person chose stays: the one chosen over a urine test, and one stored without its canonical value,
/// which is read again as for every chosen test. A value outside the limits is refused as before, and named for both.
#[tokio::test]
async fn a_blood_count_that_a_person_chose_stays() -> R {
    let e = env().await?;
    e.turned(0, SEDIMENT[0], pin).await?;
    let unread: fn(&mut ObservationIn) = |row| {
        pin(row);
        (row.value_canonical, row.unit_canonical) = (None, None);
    };
    e.suspicious(1, BLOOD, unread).await?;
    let outside = ("blood", "Leucocitos", "6500", "x10^3/µL", "4 - 11");
    let refused = e.suspicious(2, outside, unread).await?;
    e.derive_again().await?;
    let now = e.stored().await?;
    let shown: Vec<Value> = now.iter().map(|r| json!([r["loinc"], r["canonical"]])).collect();
    assert_eq!(
        shown,
        [
            json!(["6690-2", null]),
            json!(["6690-2", "6.5"]),
            json!(["6690-2", null])
        ]
    );
    let live = e.live().await?;
    assert_eq!(live[2], refused);
    assert_eq!(e.named("specimen").await?, live);
    assert_eq!(e.named("implausible").await?, [refused]);
    Ok(())
}

/// A chosen blood count told of urine only by its stored unit, which no print and no source holds: the run drops the
/// unit, as for every chosen test, and still names the result, once.
#[tokio::test]
async fn a_chosen_blood_count_that_loses_its_unit_is_still_named() -> R {
    let e = env().await?;
    let only_the_unit: fn(&mut ObservationIn) = |row| {
        pin(row);
        row.specimen = Some("Bld".into());
        (row.printed_unit, row.printed_ref_range, row.interpretation) = (None, None, None);
        (row.ref_low, row.ref_high) = (None, None);
        row.unit_ucum = Some("/[HPF]".into());
        (row.value_canonical, row.unit_canonical) = (None, None);
    };
    e.suspicious(0, BLOOD, only_the_unit).await?;
    assert_eq!(e.derive_again().await?, 1);
    assert_eq!(e.stored().await?[0]["unit"], Value::Null);
    let live = e.live().await?;
    assert_eq!(e.named("specimen").await?, live);
    assert_eq!(e.start_queues().await?, 0);
    assert_eq!(e.derive_again().await?, 0);
    assert_eq!(e.named("specimen").await?, live);
    Ok(())
}

/// A run that is cut off leaves nothing behind. After one that ends, neither a second run nor a start does anything,
/// also when a person has dismissed the notice.
#[tokio::test]
async fn the_repair_runs_once_and_can_be_cut_off() -> R {
    let e = env().await?;
    e.turned(0, SEDIMENT[0], |_| ()).await?;
    let named = e.suspicious(1, BLOOD, |_| ()).await?;
    let (before, versions) = (e.stored().await?, e.versions().await?);
    let mut cut = e.rt.pool.begin().await?;
    assert_eq!(ownhealth_normalize::rederive(&mut cut, Some(e.alex()), None).await?, 1);
    cut.rollback().await?;
    assert_eq!((e.stored().await?, e.versions().await?), (before, versions));
    assert_eq!(e.named("specimen").await?, Vec::<Uuid>::new());
    assert_eq!(e.derive_again().await?, 1);
    let done = (
        e.stored().await?,
        e.versions().await?,
        e.count("select count(*) from job").await?,
    );
    for _ in 0..2 {
        assert_eq!(e.derive_again().await?, 0);
        assert_eq!(e.start_queues().await?, 0);
        let now = (
            e.stored().await?,
            e.versions().await?,
            e.count("select count(*) from job").await?,
        );
        assert_eq!(now, done);
        assert_eq!(e.named("specimen").await?, [named]);
        assert_eq!(e.count("select count(*) from review_item").await?, 1);
        sqlx::query("update review_item set status = 'dismissed', decided_at = now()")
            .execute(&e.rt.pool)
            .await?;
    }
    Ok(())
}

/// A profile that a job of this very version has gone through is found at the next start, for a result to repair and
/// for one to name.
#[tokio::test]
async fn a_start_finds_the_results_that_a_finished_job_left() -> R {
    let e = env().await?;
    sqlx::query(
        "insert into job (kind, payload, dedupe_key, state, finished_at, result) \
         select 'normalize.rederive', jsonb_build_object('profile_id', $1::text), \
           'normalize.rederive:' || $2::text || ':' || $1::text, 'done', now(), \
           jsonb_build_object('changed', 0, 'derivation_version', $2::text, 'archive_rows', 'refreshed')",
    )
    .bind(e.alex().to_string())
    .bind(derivation_version())
    .execute(&e.rt.pool)
    .await?;
    e.turned(0, SEDIMENT[0], |_| ()).await?;
    let named = e.suspicious(1, BLOOD, |_| ()).await?;
    assert_eq!(e.start_queues().await?, 1);
    let kinds = ["normalize.rederive".to_string()];
    assert_eq!(jobs::drain(&e.rt.job_context(), "core", 10, Some(&kinds)).await?, 1);
    assert_eq!(e.codes().await?, ["5821-4", "6690-2"]);
    assert_eq!(e.named("specimen").await?, [named]);
    assert_eq!(e.start_queues().await?, 0);
    Ok(())
}

/// An archive row that waits as a blood count, counted per field of urine sediment, gets its urine test. One that
/// was measured in blood stays.
#[tokio::test]
async fn a_waiting_archive_row_of_urine_sediment_gets_its_urine_test_back() -> R {
    let e = env().await?;
    let words = ("urine", "Leucocitos", "abundantes", "/campo", "0 - 5");
    let cards = vec![e.card(SEDIMENT[0]).await?, e.card(words).await?, e.card(BLOOD).await?];
    sqlx::query("update review_item set payload = payload || '{\"archive_pdf\": true}' where id = any($1)")
        .bind(&cards)
        .execute(&e.rt.pool)
        .await?;
    let turned = json!({"loinc": "6690-2", "alias_group": "wbc", "value_canonical": null, "unit_canonical": null});
    sqlx::query(
        "update review_item set payload = jsonb_set(payload, '{observation}', payload->'observation' || $2) where id = any($1)",
    )
    .bind(&cards[..2])
    .bind(turned)
    .execute(&e.rt.pool)
    .await?;
    e.derive_again().await?;
    let now: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_array(o->'loinc', o->'alias_group', o->'specimen', o->'unit_ucum', \
           trim_scale((o->>'value_canonical')::numeric)::text, o->'unit_canonical', \
           coalesce((o #>> '{ref_basis,keep_identity}')::boolean, false)) \
         from review_item cross join lateral (select payload->'observation' as o) p \
         where id = any($1) order by array_position($1, id)",
    )
    .bind(&cards)
    .fetch_all(&e.rt.pool)
    .await?;
    assert_eq!(
        now,
        [
            json!(["5821-4", "urine_wbc_hpf", "Urine sed", "/[HPF]", "12", "/[HPF]", false]),
            json!(["5821-4", "urine_wbc_hpf", "Urine sed", "/[HPF]", null, null, false]),
            json!(["6690-2", "wbc", "Bld", "10*3/uL", "6.5", "10*3/uL", false]),
        ],
        "and nobody has chosen the test"
    );
    Ok(())
}

/// Blood counts that were measured in blood are neither changed nor named, and queue no job.
#[tokio::test]
async fn a_blood_count_measured_in_blood_is_not_named() -> R {
    let e = env().await?;
    let red = ("blood", "Hematíes", "4.8", "x10^6/µL", "4.5 - 5.9");
    for (hour, line) in [BLOOD, red].into_iter().enumerate() {
        let row = e.read(hour, line).await?.observation;
        e.store(&row).await?;
    }
    let before = e.stored().await?;
    assert_eq!(e.codes().await?, ["6690-2", "789-8"]);
    assert_eq!(e.start_queues().await?, 0);
    assert_eq!(e.derive_again().await?, 0);
    assert_eq!(e.stored().await?, before);
    assert_eq!(e.count("select count(*) from review_item").await?, 0);
    Ok(())
}

/// A person who accepted a matching archive row took the blood count as right: it stays and is named. Accepting the
/// urine test before the damage is no such mark.
#[tokio::test]
async fn a_blood_count_that_a_person_accepted_stays() -> R {
    let e = env().await?;
    let taken = e.turned(0, SEDIMENT[0], |_| ()).await?;
    let before = e.turned(1, SEDIMENT[0], |_| ()).await?;
    for id in [taken.blood, before.urine] {
        sqlx::query(
            "insert into review_item (household_id, profile_id, kind, payload, status, decided_at, result_ids) \
             values ($1, $2, 'candidate_row', '{}', 'accepted', now(), array[$3::uuid])",
        )
        .bind(e.family.household_id)
        .bind(e.alex())
        .bind(id)
        .execute(&e.rt.pool)
        .await?;
    }
    assert_eq!(e.derive_again().await?, 1);
    assert_eq!(e.codes().await?, ["6690-2", "5821-4"]);
    assert_eq!(e.named("specimen").await?, [taken.blood]);
    Ok(())
}

/// So did a person who matched an archive file with the blood count, which leaves only a link. The same match made
/// with the urine test came along with its links and is no such mark.
#[tokio::test]
async fn a_blood_count_that_a_person_matched_with_an_archive_stays() -> R {
    let e = env().await?;
    let sha = "a7".repeat(32);
    let file = NewDocument::upload(e.family.household_id, Some(e.alex()), &sha, "application/pdf", 10);
    let file = create_document(&mut *e.rt.pool.acquire().await?, &file).await?.id;
    let page = |line: usize| SrcIn {
        profile_id: Some(e.alex()),
        document_id: Some(file),
        page_no: Some(1),
        import_ref: Some(format!("archive:synthetic#L{line}")),
        actor_kind: "user".into(),
        actor_id: Some(e.family.user("alex")),
        ..SrcIn::new("document_region")
    };
    e.linked_since_the_damage_or_before([page(1), page(2)]).await
}

/// So did a person who typed the same blood count again: the entry only adds a link to the stored result. One typed
/// again as a urine test, before the damage, is no such mark.
#[tokio::test]
async fn a_blood_count_that_a_person_typed_again_stays() -> R {
    let e = env().await?;
    let typed = || SrcIn {
        profile_id: Some(e.alex()),
        label: Some("manual".into()),
        ..SrcIn::manual(Some(e.family.user("alex")))
    };
    e.linked_since_the_damage_or_before([typed(), typed()]).await
}

/// A version that something else than a re-derivation put over the urine test proves nothing, also with the same
/// source, name and value.
#[tokio::test]
async fn a_blood_count_that_no_re_derivation_made_stays() -> R {
    let e = env().await?;
    let row = e.read(0, SEDIMENT[0]).await?.observation;
    let first = e.store(&row).await?;
    let blood = e
        .replace(first.id, &as_blood(&row), SrcRef::Id(first.src_id), "corrected")
        .await?;
    assert_eq!(e.derive_again().await?, 0);
    assert_eq!(e.codes().await?, ["6690-2"]);
    assert_eq!(e.named("specimen").await?, [blood]);
    Ok(())
}

/// A notice for a refused value does not hide that a result may be of urine, nor the other way round. Each is told
/// once.
#[tokio::test]
async fn a_result_is_named_for_each_reason_once() -> R {
    let e = env().await?;
    let unread: fn(&mut ObservationIn) = |row| {
        pin(row);
        (row.value_canonical, row.unit_canonical) = (None, None);
    };
    let outside = ("blood", "Leucocitos", "6500", "x10^3/µL", "4 - 11");
    let ids = [
        e.suspicious(0, outside, unread).await?,
        e.suspicious(1, outside, unread).await?,
    ];
    e.notice(
        e.alex(),
        json!([{"old": ids[0], "reason": "implausible"}, {"old": ids[1], "reason": "specimen"}]),
    )
    .await?;
    for _ in 0..2 {
        assert_eq!(e.derive_again().await?, 0);
        assert_eq!(e.named("specimen").await?, ids);
        assert_eq!(e.named("implausible").await?, ids);
        assert_eq!(e.start_queues().await?, 0);
    }
    Ok(())
}

/// A notice speaks for the result that it named, not for the one a person entered in its place since: that one is
/// named too.
#[tokio::test]
async fn a_result_that_a_person_entered_over_a_named_one_is_named_too() -> R {
    let e = env().await?;
    let first = e.suspicious(0, BLOOD, |_| ()).await?;
    e.derive_again().await?;
    assert_eq!(e.named("specimen").await?, [first]);
    let mut row = e
        .read(0, ("blood", "Leucocitos", "6.8", "x10^3/µL", "4 - 11"))
        .await?
        .observation;
    row.specimen = Some("Urine sed".into());
    let second = e
        .replace(first, &row, SrcRef::New(SrcIn::manual(None)), "corrected")
        .await?;
    e.derive_again().await?;
    let named = e.named("specimen").await?;
    assert_eq!((named.len(), named.contains(&second)), (2, true), "{named:?}");
    Ok(())
}

/// A urine result outside the limits is refused, as every re-derivation refuses one. The blood count stays and is
/// named for its specimen alone, and no later start comes back to it.
#[tokio::test]
async fn a_urine_result_outside_the_limits_is_named_and_left() -> R {
    let e = env().await?;
    let turned = e
        .turned(0, ("urine", "Leucocitos", "1500", "/campo", "0 - 5"), |_| ())
        .await?;
    assert_eq!(e.derive_again().await?, 0);
    assert_eq!(e.live().await?, [turned.blood]);
    assert_eq!(e.named("specimen").await?, [turned.blood]);
    assert_eq!(e.named("implausible").await?, Vec::<Uuid>::new());
    for _ in 0..2 {
        assert_eq!(e.start_queues().await?, 0);
    }
    Ok(())
}

/// A count per microlitre can be a true blood count that an older version misread: an earlier urine version alone
/// does not turn it, and it is named.
#[tokio::test]
async fn a_count_per_volume_with_an_earlier_urine_version_stays() -> R {
    let e = env().await?;
    let turned = e
        .turned(0, ("urine", "Leucocitos", "6500", "/µL", "0 - 25"), |row| {
            row.value_canonical = "6.5".parse().ok();
            row.unit_canonical = Some("10*3/uL".into());
        })
        .await?;
    assert_eq!(turned.row.loinc.as_deref(), Some("5821-4"), "the earlier version");
    let before = e.stored().await?;
    assert_eq!(e.derive_again().await?, 0);
    assert_eq!(e.stored().await?, before);
    assert_eq!(e.named("specimen").await?, [turned.blood]);
    Ok(())
}

/// A notice whose list is no list stops neither the start nor the run.
#[tokio::test]
async fn a_notice_without_a_list_stops_nothing() -> R {
    let e = env().await?;
    let named = e.suspicious(0, BLOOD, |_| ()).await?;
    for held in [
        Value::Null,
        json!({"old": named, "reason": "specimen"}),
        json!("specimen"),
    ] {
        e.notice(e.alex(), held).await?;
    }
    assert_eq!(e.start_queues().await?, 1);
    e.derive_again().await?;
    assert_eq!(e.named("specimen").await?, [named]);
    Ok(())
}

/// Nor does an entry that names no result.
#[tokio::test]
async fn a_notice_entry_without_a_result_stops_nothing() -> R {
    let e = env().await?;
    let named = e.suspicious(0, BLOOD, |_| ()).await?;
    e.notice(e.alex(), json!([{"reason": "implausible"}])).await?;
    e.derive_again().await?;
    assert_eq!(e.named("specimen").await?, [named]);
    Ok(())
}

/// What another profile holds says nothing about a result: neither an earlier urine version nor a notice.
#[tokio::test]
async fn another_profile_says_nothing_about_a_result() -> R {
    let e = env().await?;
    let sam = e.family.profile("sam");
    let named = e.suspicious(0, BLOOD, |_| ()).await?;
    e.notice(sam, json!([{"old": named, "reason": "specimen"}])).await?;
    let mut theirs = e.read(1, SEDIMENT[0]).await?.observation;
    theirs.profile_id = sam;
    let theirs = e.store(&theirs).await?.id;
    sqlx::query(
        "update observation set status = 'superseded', superseded_at = now(), status_reason = $2 where id = $1",
    )
    .bind(theirs)
    .bind(DERIVED_AGAIN)
    .execute(&e.rt.pool)
    .await?;
    let sound = e.read(1, BLOOD).await?.observation;
    let mut tx = e.rt.pool.begin().await?;
    let options = CommitOptions {
        supersedes: Some(theirs),
        ..CommitOptions::new("person")
    };
    commit_observation(&mut tx, &sound, &SrcRef::New(SrcIn::manual(None)), options).await?;
    tx.commit().await?;
    assert_eq!(e.start_queues().await?, 1);
    assert_eq!(e.derive_again().await?, 0);
    assert_eq!(e.named("specimen").await?, [named]);
    Ok(())
}

/// Every other result keeps the specimen it is stored with, byte for byte, where its code says another one or none.
#[tokio::test]
async fn a_stored_specimen_stays_as_it_is_written() -> R {
    let e = env().await?;
    let mut fluid = e
        .read(0, ("CSF", "Zzsintetica ficticia", "5", "mg/dL", "0 - 10"))
        .await?
        .observation;
    fluid.specimen = Some("CSF".into());
    assert_eq!(fluid.loinc, None, "a name that no table knows");
    let mut urine = e.read(1, SEDIMENT[0]).await?.observation;
    urine.specimen = Some("Urine".into());
    for row in [fluid, urine] {
        e.store(&row).await?;
    }
    let before = e.stored().await?;
    for _ in 0..2 {
        assert_eq!(e.derive_again().await?, 0);
        assert_eq!(e.stored().await?, before);
    }
    Ok(())
}

/// A suspicious result with an older spelling of its unit, or with another unit than the printed one: the run writes no
/// new version for that. A new birth date writes one for the first, with the unit as it was.
#[tokio::test]
async fn an_older_spelling_of_a_unit_is_no_change() -> R {
    let e = env().await?;
    let banded = (
        "blood",
        "Leucocitos",
        "15",
        "x10^3/µL",
        "18-49 años: 4-11; 50-99 años: 4-20",
    );
    e.suspicious(0, banded, |row| row.unit_ucum = Some("K/uL".into()))
        .await?;
    // the print of this one names another unit than the stored one
    e.suspicious(1, BLOOD, |row| row.unit_ucum = Some("/[HPF]".into()))
        .await?;
    let before = e.stored().await?;
    assert_eq!(json!([before[0]["unit"], before[0]["flag"]]), json!(["K/uL", "H"]));
    for _ in 0..2 {
        assert_eq!(e.derive_again().await?, 0);
    }
    e.born("1960-01-01").await?;
    assert_eq!(e.derive_again().await?, 1);
    let now = e.stored().await?;
    assert_eq!(
        json!([now[0]["unit"], now[0]["high"], now[0]["flag"]]),
        json!(["K/uL", "20", "N"])
    );
    assert_eq!(now[1], before[1]);
    assert_eq!(now[1]["unit"], "/[HPF]");
    assert_eq!(e.derive_again().await?, 0);
    Ok(())
}

/// A result in words gets its urine test and no canonical unit, as the next run would leave it.
#[tokio::test]
async fn cells_told_in_words_get_no_canonical_unit() -> R {
    let e = env().await?;
    let turned = e
        .turned(0, ("urine", "Leucocitos", "abundantes", "/campo", "0 - 5"), |_| ())
        .await?;
    assert_eq!(
        (turned.row.loinc.as_deref(), turned.row.value_num),
        (Some("5821-4"), None)
    );
    assert_eq!(e.derive_again().await?, 1);
    let now = e.stored().await?;
    assert_eq!(
        json!([now[0]["loinc"], now[0]["canonical"], now[0]["canonical_unit"]]),
        json!(["5821-4", null, null])
    );
    assert_eq!(e.derive_again().await?, 0);
    Ok(())
}
