use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use axum::Router;
use ownhealth_core::Runtime;

use ownhealth_core::access::SCOPES;
use ownhealth_core::break_glass::CATEGORIES;

use super::{
    Bg, Client, CommitOptions, R, Resp, SrcIn, SrcRef, Uuid, candidate, commit_observation, document_page, json, lab,
    lab_document, record, record_uses, seed_genome, seed_medications, setup,
};

const GET_ROUTES: &[&str] = &[
    "/audit",
    "/audit/chain",
    "/audit/who",
    "/auth/invite/{code}",
    "/auth/oidc/callback",
    "/auth/oidc/login",
    "/auth/passkeys",
    "/auth/state",
    "/brands",
    "/break-glass",
    "/break-glass/requests/{id}",
    "/connectors/callback",
    "/connectors/clients",
    "/connectors/profiles",
    "/documents/{document_id}",
    "/documents/{document_id}/file",
    "/documents/{document_id}/pages/{page_no}/words",
    "/documents/{document_id}/pages/{page}",
    "/documents/{id}/archive",
    "/documents/{id}/facts",
    "/drugs/lookup",
    "/genome/carrier-couple",
    "/household",
    "/ics/{file}",
    "/imports/review/{proposal_id}",
    "/inboxes",
    "/inboxes/health",
    "/inboxes/quarantine",
    "/inboxes/{id}",
    "/inboxes/{id}/health",
    "/inboxes/{id}/runs",
    "/inboxes/{id}/senders",
    "/jobs",
    "/mcp/session-report",
    "/me",
    "/notifications",
    "/oauth/consents",
    "/oauth/requests/{id}",
    "/profiles",
    "/profiles/{p}/appointments",
    "/profiles/{p}/appointments/{appointment_id}",
    "/profiles/{p}/break-glass",
    "/profiles/{p}/calculators",
    "/profiles/{p}/calendar-feeds",
    "/profiles/{p}/cgm/summary",
    "/profiles/{p}/cycle",
    "/profiles/{p}/cycle/export",
    "/profiles/{p}/cycle/history",
    "/profiles/{p}/cycle/intervals",
    "/profiles/{p}/cycle/intervals/{interval_id}",
    "/profiles/{p}/cycle/{entry_id}",
    "/profiles/{p}/cycle/{entry_id}/versions",
    "/profiles/{p}/dashboard",
    "/profiles/{p}/directives",
    "/profiles/{p}/directives/{directive_id}",
    "/profiles/{p}/documents",
    "/profiles/{p}/dose-events",
    "/profiles/{p}/dose-events/{log_id}",
    "/profiles/{p}/drug-check",
    "/profiles/{p}/due",
    "/profiles/{p}/family",
    "/profiles/{p}/family-shares",
    "/profiles/{p}/family/documents",
    "/profiles/{p}/family/evidence",
    "/profiles/{p}/family/{id}/documents/{doc}",
    "/profiles/{p}/gaps",
    "/profiles/{p}/gaps/{key}/letter.pdf",
    "/profiles/{p}/genome",
    "/profiles/{p}/genome/events",
    "/profiles/{p}/genome/files",
    "/profiles/{p}/genome/variant",
    "/profiles/{p}/genome/withdrawn",
    "/profiles/{p}/ice",
    "/profiles/{p}/next-draw",
    "/profiles/{p}/next-draw.pdf",
    "/profiles/{p}/notes",
    "/profiles/{p}/notes/{note_id}",
    "/profiles/{p}/notes/{note_id}/history",
    "/profiles/{p}/observations",
    "/profiles/{p}/pedigree",
    "/profiles/{p}/pregnancy-episodes",
    "/profiles/{p}/pregnancy-episodes/{log_id}",
    "/profiles/{p}/prevention-answers",
    "/profiles/{p}/records/{kind}",
    "/profiles/{p}/records/{kind}/{record_id}",
    "/profiles/{p}/shl",
    "/profiles/{p}/shl/{id}/access",
    "/profiles/{p}/status",
    "/profiles/{p}/summary/{print}/check",
    "/profiles/{p}/supplement-plans",
    "/profiles/{p}/supplement-plans/{plan_id}",
    "/profiles/{p}/timeline",
    "/profiles/{p}/trend",
    "/profiles/{p}/vendor-scores",
    "/profiles/{p}/visit-questions",
    "/profiles/{p}/wearables/derived",
    "/profiles/{p}/wearables/derived/{id}",
    "/profiles/{p}/wearables/summary",
    "/profiles/{p}/wearables/{metric}",
    "/review",
    "/review/{item_id}",
    "/review/{item_id}/family-preview",
    "/rules",
    "/shl/{id}/file/{ticket}",
    "/shl/{id}/ice",
    "/sources/{src_id}",
    "/sources/{src_id}/printed",
    "/tokens",
    "/tokens/{token_id}/usage",
    "/wearables/setup",
];

#[test]
fn emergency_use_sweep_covers_every_registered_get_route() {
    fn find_get_routes(dir: &Path, pattern: &regex::Regex, found: &mut BTreeSet<String>) {
        for entry in dir.read_dir().expect("route source directory") {
            let path = entry.expect("route source entry").path();
            if path.is_dir() {
                find_get_routes(&path, pattern, found);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let source = std::fs::read_to_string(path).expect("route source");
                found.extend(pattern.captures_iter(&source).map(|m| m[1].to_string()));
            }
        }
    }

    let pattern = regex::Regex::new(r#"\.route\(\s*"([^"]+)"\s*,\s*get\s*\("#).expect("route pattern");
    let mut routes = BTreeSet::new();
    find_get_routes(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src/routes"),
        &pattern,
        &mut routes,
    );
    // Health log kinds share one generic router: each adds its list and its record.
    for spec in ownhealth_core::health_log::KINDS {
        routes.insert(format!("/profiles/{{p}}/{}", spec.path));
        routes.insert(format!("/profiles/{{p}}/{}/{{log_id}}", spec.path));
    }
    assert_eq!(routes, GET_ROUTES.iter().map(|route| route.to_string()).collect());
}

async fn paths(b: &mut Bg, sam: &mut Client) -> anyhow::Result<Vec<(String, &'static str)>> {
    seed_genome(b).await?;
    seed_medications(b).await?;
    record(
        b,
        "visit",
        json!({
            "profile_id": b.alex_id(), "period_start": "2025-11-10T09:30:00Z",
            "reason_text": "Synthetic visit", "provider_name": "LabNorte",
        }),
    )
    .await?;

    let profile = b.alex_id();
    let doc = lab_document(b).await?;
    document_page(b, doc).await?;
    let item = candidate(b, Some(doc)).await?;

    let mut tx = b.env.pool().begin().await?;
    let medication: Uuid = sqlx::query_scalar(
        "select id from medication_statement where profile_id = $1 and sensitivity = '{}' order by id limit 1",
    )
    .bind(profile)
    .fetch_one(&mut *tx)
    .await?;
    let medication = medication.to_string();
    let appt_src = SrcRef::New(SrcIn {
        profile_id: Some(profile),
        label: Some("manual".into()),
        ..SrcIn::manual(Some(b.env.user("alex")))
    });
    let appointment = ownhealth_core::care_plans::add_appointment(
        &mut tx,
        &ownhealth_core::care_plans::AppointmentIn {
            profile_id: profile,
            title: "Follow-up visit".into(),
            starts_at: chrono::DateTime::parse_from_rfc3339("2027-02-12T10:30:00+01:00")?,
            ends_at: None,
            appointment_status: "planned".into(),
            provider: Some("Dr. Rivera".into()),
            location: None,
            prep: Some("Bring lab printout.".into()),
            visit_id: None,
            effective_at: None,
            sensitivity: Vec::new(),
        },
        &appt_src,
        ownhealth_core::care_plans::CarePlanOptions::new("person", false),
    )
    .await?
    .id
    .to_string();
    let supplement_plan = ownhealth_core::care_plans::add_supplement_plan(
        &mut tx,
        &ownhealth_core::care_plans::SupplementPlanIn {
            profile_id: profile,
            name: "Vitamin D3".into(),
            decision: "planned".into(),
            dose_text: Some("2000 IU".into()),
            schedule_text: Some("daily".into()),
            reason_text: None,
            starts_on: None,
            ends_on: None,
            course_id: None,
            effective_at: None,
            sensitivity: Vec::new(),
        },
        &appt_src,
        ownhealth_core::care_plans::CarePlanOptions::new("person", false),
    )
    .await?
    .id
    .to_string();
    let mut citation = SrcIn::new("document_region");
    citation.profile_id = Some(profile);
    citation.document_id = Some(doc);
    citation.page_no = Some(1);
    citation.bbox = Some([10.0, 20.0, 30.0, 40.0]);
    citation.actor_kind = "system".into();
    let plain = commit_observation(
        &mut tx,
        &lab(profile, "97", false)?,
        &SrcRef::New(citation),
        CommitOptions::new("import"),
    )
    .await?;
    sqlx::query("insert into job(kind, state, payload, result) values ('import.fit', 'done', $1, $2)")
        .bind(json!({"profile_id": profile}))
        .bind(json!({"samples": 2}))
        .execute(&mut *tx)
        .await?;
    // document import jobs: their filename and error need the scope of their document (read:labs here)
    sqlx::query(
        "insert into job(kind, state, payload, result) values ('import.pdf', 'done', $1, $2), \
         ('import.fhir_bundle', 'done', $3, $4)",
    )
    .bind(json!({"profile_id": profile, "document_id": doc, "filename": "analitica.pdf"}))
    .bind(json!({"accepted": 1}))
    .bind(json!({"profile_id": profile, "filename": "bundle.json"}))
    .bind(json!({"document_id": doc, "accepted": 1}))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let gaps = b.alex.get("/api/profiles/alex/gaps").await?;
    assert_eq!(gaps.status, 200, "{:?}", gaps.json);
    let key = gaps.json["items"][0]["key"].as_str().unwrap_or("unavailable");
    let grant = SCOPES
        .iter()
        .copied()
        .filter(|scope| !scope.starts_with("write:"))
        .collect::<Vec<_>>();
    b.grant_sam("guardian", &grant).await?;
    let feed = sam.post("/api/profiles/alex/calendar-feeds", &json!({})).await?;
    assert_eq!(feed.status, 201, "{:?}", feed.json);
    let file = feed.json["path"]
        .as_str()
        .expect("calendar feed path")
        .trim_start_matches("/api/ics/");

    let note = b
        .alex
        .post(
            "/api/profiles/alex/notes",
            &json!({
                "kind": "note",
                "title": "Synthetic visit summary",
                "body": "Synthetic non-sensitive note body.",
                "quotes": [{
                    "src_id": &plain.src_id,
                    "page_no": 1,
                    "quoted_text": "LabNorte sampleword 97 mg/dL",
                }],
            }),
        )
        .await?;
    assert_eq!(note.status, 201, "{:?}", note.json);
    let note_id = note.json["id"].as_str().expect("note id").to_string();

    let directive = b
        .alex
        .post(
            "/api/profiles/alex/directives",
            &json!({
                "title": "Synthetic care preference",
                "body": "Synthetic non-sensitive directive body.",
            }),
        )
        .await?;
    assert_eq!(directive.status, 201, "{:?}", directive.json);
    let directive_id = directive.json["id"].as_str().expect("directive id").to_string();

    let cycle = b
        .alex
        .post(
            "/api/profiles/alex/cycle",
            &json!({
                "date": "2026-11-20",
                "flow": "medium",
            }),
        )
        .await?;
    assert_eq!(cycle.status, 201, "{:?}", cycle.json);
    let entry_id = cycle.json["id"].as_str().expect("cycle entry id").to_string();
    let period = b
        .alex
        .post(
            "/api/profiles/alex/cycle/intervals",
            &json!({"start_on": "2026-10-01", "end_on": "2026-10-05"}),
        )
        .await?;
    assert_eq!(period.status, 201, "{:?}", period.json);
    let interval_id = period.json["id"].as_str().expect("period id").to_string();

    // Read an existing series so the emergency grant changes the response on both wearable routes.
    let mut upload = json!({"filename": "steps.csv", "csv": concat!(
        "date,metric,statistic,value,unit,source_id,providers,method_key,method_version,config_digest,timezone,boundary,coverage,sample_count,sensitive\n",
        "2026-03-29,steps,sum,280,count,Sample phone,apple_health,step-sum,1,null,Europe/Madrid,day,0.5,10,false\n",
    )});
    let preview = b
        .alex
        .post("/api/profiles/alex/wearables/derived/preview", &upload)
        .await?;
    assert_eq!(preview.status, 200, "{:?}", preview.json);
    upload["checksum"] = preview.json["checksum"].clone();
    let saved = b
        .alex
        .post("/api/profiles/alex/wearables/derived/import", &upload)
        .await?;
    assert_eq!(saved.status, 200, "{:?}", saved.json);
    let series = saved.json["id"].as_str().expect("derived series id");

    let dose = b
        .alex
        .post(
            "/api/profiles/alex/dose-events",
            &json!({
                "medicine": "Synthetic sertraline",
                "dose_state": "taken",
                "occurred_at": "2026-11-20T08:00:00Z",
                "sensitivity": ["mental_health"],
            }),
        )
        .await?;
    assert_eq!(dose.status, 201, "{:?}", dose.json);
    let log_id = dose.json["id"].as_str().expect("dose id").to_string();
    let pregnancy = b
        .alex
        .post(
            "/api/profiles/alex/pregnancy-episodes",
            &json!({
                "start_on": "2026-06-01",
                "start_precision": "month",
                "estimated_due_on": "2027-03-01",
            }),
        )
        .await?;
    assert_eq!(pregnancy.status, 201, "{:?}", pregnancy.json);
    let pregnancy_id = pregnancy.json["id"].as_str().expect("pregnancy id").to_string();

    let unavailable = Uuid::nil().to_string();
    let doc = doc.to_string();
    let item = item.to_string();
    let document_path = format!("/documents/{doc}/");
    let mut paths = Vec::new();
    for &route in GET_ROUTES {
        let path = route
            .replace("/documents/{id}/", &document_path)
            .replace("{p}", "alex")
            .replace("{document_id}", &doc)
            .replace("{doc}", &doc)
            .replace("{item_id}", &item)
            .replace("{proposal_id}", &unavailable)
            .replace("{src_id}", &plain.src_id)
            .replace("{key}", key)
            .replace("{page_no}", "1")
            .replace("{page}", "1.png")
            .replace("{kind}", "medication")
            .replace("{record_id}", &medication)
            .replace("{appointment_id}", &appointment)
            .replace("{plan_id}", &supplement_plan)
            .replace("{metric}", "resting_hr")
            .replace("{file}", file)
            .replace("wearables/derived/{id}", &format!("wearables/derived/{series}"))
            .replace("{id}", &unavailable)
            .replace("{note_id}", &note_id)
            .replace("{directive_id}", &directive_id)
            .replace("{entry_id}", &entry_id)
            .replace("{interval_id}", &interval_id)
            .replace(
                "{log_id}",
                if route.starts_with("/profiles/{p}/pregnancy-episodes/") {
                    &pregnancy_id
                } else {
                    &log_id
                },
            )
            .replace("{token_id}", &unavailable)
            .replace("{print}", "0")
            .replace("{ticket}", "unavailable")
            .replace("{code}", "unavailable");
        let query = match route {
            "/audit" => "?profile=alex",
            "/audit/who" => "?profile=alex",
            "/drugs/lookup" => "?name=atorvastatin",
            "/genome/carrier-couple" => "?a=alex&b=sam",
            "/profiles/{p}/cgm/summary" => "?end=2026-11-23",
            "/profiles/{p}/cycle" => "?as_of=2026-11-23",
            "/profiles/{p}/cycle/history" => "?as_of=2026-11-23",
            "/profiles/{p}/documents" => "?q=sampleword",
            "/profiles/{p}/drug-check" => "?drug=atorvastatin",
            "/profiles/{p}/genome/variant" => "?rsid=rs4244285",
            "/profiles/{p}/observations" => "?category=laboratory",
            "/profiles/{p}/trend" => "?code=ldl_c",
            "/profiles/{p}/wearables/derived/{id}" => "?metric=steps&statistic=sum&from=2026-03-29&to=2026-03-29",
            "/review" => "?profile=alex",
            "/sources/{src_id}" => "?include_text=true",
            _ => "",
        };
        paths.push((
            format!("/api/{path}{query}", path = path.trim_start_matches('/')),
            route,
        ));
    }
    paths.push((
        "/api/profiles/alex/observations?category=vital-signs".into(),
        "/profiles/{p}/observations",
    ));
    paths.push((
        "/api/profiles/alex/observations?category=activity".into(),
        "/profiles/{p}/observations",
    ));
    Ok(paths)
}

fn differs(route: &str, grant: &Resp, emergency: &Resp) -> bool {
    if grant.status != emergency.status {
        return true;
    }
    if route == "/ics/{file}" {
        fn events(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
            bytes
                .split(|b| *b == b'\n')
                .filter(|line| !line.starts_with(b"DTSTAMP:"))
        }
        return !events(&grant.bytes).eq(events(&emergency.bytes));
    }
    if grant.json.is_null() && emergency.json.is_null() {
        grant.bytes != emergency.bytes
    } else {
        grant.json != emergency.json
    }
}

#[tokio::test]
async fn changed_get_responses_record_use_for_each_added_scope() -> R {
    let mut b = setup().await?;
    let mut sam = b.sam().await?;
    let paths = paths(&mut b, &mut sam).await?;
    // The same session and database, including the active request. The router without the
    // emergency-use recorder only sees ordinary grants, so lifecycle and audit metadata match.
    let mut grant_only = sam.clone();
    let runtime = Runtime {
        settings: Arc::new(b.env.settings.clone()),
        ..b.env.rt.clone()
    };
    grant_only.app = Router::new()
        .nest("/api", ownhealth_api::routes::all())
        .with_state(runtime);
    let mut missing = Vec::new();
    let mut changed = BTreeSet::new();

    for added in CATEGORIES {
        let ordinary: Vec<_> = SCOPES
            .iter()
            .copied()
            .filter(|s| *s != added && !s.starts_with("write:"))
            .collect();
        b.grant_sam("guardian", &ordinary).await?;
        let id = b.open_for(b.env.user("sam"), &mut sam, json!([added])).await?;
        for (path, route) in &paths {
            let grant = grant_only.get(path).await?;
            let before = record_uses(&b, id).await?;
            let r = sam.get(path).await?;
            assert_ne!(r.status, 500, "{added} {route}: {:?}", r.json);
            if r.status.is_success() && differs(route, &grant, &r) {
                changed.insert((added, *route));
                let after = record_uses(&b, id).await?;
                if after != (before.0 + 1, before.1 + 1) {
                    missing.push((added, route));
                }
            }
        }

        let revoked = b
            .alex
            .post(
                &format!("/api/profiles/alex/break-glass/requests/{id}/revoke"),
                &json!({}),
            )
            .await?;
        assert_eq!(revoked.status, 200, "{:?}", revoked.json);
    }

    assert!(changed.contains(&("read:records", "/profiles/{p}/genome")));
    assert!(changed.contains(&("read:records", "/profiles/{p}/records/{kind}/{record_id}")));
    assert!(changed.contains(&("read:records", "/profiles/{p}/appointments")));
    assert!(changed.contains(&("read:records", "/profiles/{p}/appointments/{appointment_id}")));
    assert!(changed.contains(&("read:records", "/profiles/{p}/supplement-plans")));
    assert!(changed.contains(&("read:records", "/profiles/{p}/supplement-plans/{plan_id}")));
    assert!(changed.contains(&("read:documents_text", "/profiles/{p}/documents")));
    assert!(changed.contains(&("read:wearables", "/jobs")));
    assert!(changed.contains(&("read:wearables", "/profiles/{p}/wearables/derived")));
    assert!(changed.contains(&("read:wearables", "/profiles/{p}/wearables/derived/{id}")));
    assert!(changed.contains(&("read:labs", "/documents/{id}/facts")));
    assert!(!changed.iter().any(|(_, route)| *route == "/documents/{id}/archive"));
    assert!(changed.contains(&("read:labs", "/jobs")));
    assert!(changed.contains(&("read:labs", "/sources/{src_id}/printed")));
    assert!(changed.contains(&("read:labs", "/profiles/{p}/notes/{note_id}")));
    assert!(changed.contains(&("read:records", "/profiles/{p}/notes/{note_id}")));
    assert!(changed.contains(&("read:records", "/profiles/{p}/notes/{note_id}/history")));
    assert!(changed.contains(&("read:records", "/profiles/{p}/directives/{directive_id}")));
    assert!(
        missing.is_empty(),
        "Changed successful GET responses without one audit row and one notice: {missing:?}"
    );
    Ok(())
}

/// The sweep above reaches the shared-evidence download with an unknown relative, so it only sees
/// 404. A real shared attachment downloads with ordinary access and stays closed to emergency-only
/// access, which never reads shared evidence.
#[tokio::test]
async fn a_shared_attachment_downloads_with_ordinary_access_and_not_with_emergency_access() -> R {
    use ownhealth_core::blobs::BlobOwner;
    let mut b = setup().await?;
    let mut sam = b.sam().await?;
    let id = Uuid::new_v4();
    let bytes = b"Fictional family register page";
    let sha = b.env.rt.blobs.put_bytes(BlobOwner::Pending(id), bytes)?;
    sqlx::query(
        "insert into family_ancestor_document (id, staged_profile_id, uploaded_by, blob_sha256, mime, size_bytes)
         values ($1, $2, $3, decode($4, 'hex'), 'application/octet-stream', $5)",
    )
    .bind(id)
    .bind(b.alex_id())
    .bind(b.env.user("alex"))
    .bind(&sha)
    .bind(bytes.len() as i64)
    .execute(b.env.pool())
    .await?;
    let created = b
        .alex
        .post(
            "/api/profiles/alex/family",
            &json!({"relationship":"GGRFTH", "shared":true, "deceased":true, "attach_document_ids":[id]}),
        )
        .await?;
    assert_eq!(created.status, 201, "{:?}", created.json);
    let member = created.json["id"].as_str().expect("shared member ID");
    let path = format!("/api/profiles/alex/family/{member}/documents/{id}");

    let ordinary: Vec<&str> = SCOPES.iter().copied().filter(|s| !s.starts_with("write:")).collect();
    b.grant_sam("guardian", &ordinary).await?;
    let granted = sam.get(&path).await?;
    assert_eq!(granted.status, 200, "{:?}", granted.json);
    assert_eq!(granted.bytes.as_slice(), bytes.as_slice());

    let without_records: Vec<&str> = ordinary.iter().copied().filter(|s| *s != "read:records").collect();
    b.grant_sam("guardian", &without_records).await?;
    b.open_for(b.env.user("sam"), &mut sam, json!(["read:records"])).await?;
    let emergency = sam.get(&path).await?;
    assert_eq!(emergency.status, 404, "{:?}", emergency.json);
    Ok(())
}

/// An emergency grant for another category leaves ordinary access to a shared attachment as it
/// was: the download still answers 200 with the same bytes.
#[tokio::test]
async fn a_shared_attachment_still_downloads_with_ordinary_access_during_another_emergency_grant() -> R {
    use ownhealth_core::blobs::BlobOwner;
    let mut b = setup().await?;
    let mut sam = b.sam().await?;
    let id = Uuid::new_v4();
    let bytes = b"Fictional family register page";
    let sha = b.env.rt.blobs.put_bytes(BlobOwner::Pending(id), bytes)?;
    sqlx::query(
        "insert into family_ancestor_document (id, staged_profile_id, uploaded_by, blob_sha256, mime, size_bytes)
         values ($1, $2, $3, decode($4, 'hex'), 'application/octet-stream', $5)",
    )
    .bind(id)
    .bind(b.alex_id())
    .bind(b.env.user("alex"))
    .bind(&sha)
    .bind(bytes.len() as i64)
    .execute(b.env.pool())
    .await?;
    let created = b
        .alex
        .post(
            "/api/profiles/alex/family",
            &json!({"relationship":"GGRFTH", "shared":true, "deceased":true, "attach_document_ids":[id]}),
        )
        .await?;
    assert_eq!(created.status, 201, "{:?}", created.json);
    let member = created.json["id"].as_str().expect("shared member ID");
    let path = format!("/api/profiles/alex/family/{member}/documents/{id}");

    let ordinary: Vec<&str> = SCOPES
        .iter()
        .copied()
        .filter(|s| !s.starts_with("write:") && *s != "read:labs")
        .collect();
    b.grant_sam("guardian", &ordinary).await?;
    b.open_for(b.env.user("sam"), &mut sam, json!(["read:labs"])).await?;
    let during = sam.get(&path).await?;
    assert_eq!(during.status, 200, "{:?}", during.json);
    assert_eq!(during.bytes.as_slice(), bytes.as_slice());
    Ok(())
}

/// A note citation that only emergency access opens: reading it is an emergency use, as opening the
/// source directly is, and a change sees it with the writer's own grant, so emergency access neither
/// drops it nor lets the writer add it.
#[tokio::test]
async fn a_note_citation_only_break_glass_opens_is_a_use_and_no_change_follows_it() -> R {
    let mut b = setup().await?;
    let mut sam = b.sam().await?;
    let profile = b.alex_id();
    let mut tx = b.env.pool().begin().await?;
    let mut src = SrcIn::new("manual");
    src.profile_id = Some(profile);
    src.actor_kind = "system".into();
    let cited = commit_observation(
        &mut tx,
        &lab(profile, "97", false)?,
        &SrcRef::New(src),
        CommitOptions::new("import"),
    )
    .await?
    .src_id;
    tx.commit().await?;
    let note = b
        .alex
        .post(
            "/api/profiles/alex/notes",
            &json!({"kind": "note", "body": "Synthetic note citing a lab result.", "sources": [cited]}),
        )
        .await?;
    assert_eq!(note.status, 201, "{:?}", note.json);
    let note_id = note.json["id"].as_str().expect("note id").to_string();

    // Sam's own grant reads records but not labs; the request adds labs.
    b.grant_sam("guardian", &["read:records"]).await?;
    let request = b.open_for(b.env.user("sam"), &mut sam, json!(["read:labs"])).await?;
    for path in [
        format!("/api/profiles/alex/notes/{note_id}"),
        format!("/api/profiles/alex/notes/{note_id}/history"),
    ] {
        let before = record_uses(&b, request).await?;
        let r = sam.get(&path).await?;
        assert_eq!(r.status, 200, "{path}: {:?}", r.json);
        let sources = if path.ends_with("/history") {
            r.json["items"][0]["sources"].clone()
        } else {
            r.json["sources"].clone()
        };
        assert_eq!(sources, json!([cited]), "{path}");
        assert_eq!(
            record_uses(&b, request).await?,
            (before.0 + 1, before.1 + 1),
            "{path}: a citation only the request opens is an emergency use"
        );
    }

    // A correction that sends no citations keeps the one Sam's own grant cannot open.
    let r = sam
        .post(
            &format!("/api/profiles/alex/notes/{note_id}/correct"),
            &json!({"kind": "note", "body": "Synthetic note, corrected by Sam.", "sources": [],
                    "reason": "Synthetic wording"}),
        )
        .await?;
    assert_eq!(r.status, 201, "{:?}", r.json);
    let new_id = r.json["id"].as_str().expect("new note id").to_string();
    let owner = b.alex.get(&format!("/api/profiles/alex/notes/{new_id}")).await?;
    assert_eq!(owner.json["sources"], json!([cited]), "{:?}", owner.json);

    // Nor can Sam cite it anew: emergency access only reads.
    let r = sam
        .post(
            "/api/profiles/alex/notes",
            &json!({"kind": "note", "body": "Synthetic note by Sam.", "sources": [cited]}),
        )
        .await?;
    assert_eq!((r.status.as_u16(), r.code()), (404, "unknown"), "{:?}", r.json);
    Ok(())
}

/// `/review/{item_id}/family-preview` returns 200 with preview data on an ordinary grant that
/// supplies `read:records`, and stays unavailable when only emergency access supplies `read:records`.
#[tokio::test]
async fn family_preview_requires_own_grant_not_emergency_access() -> R {
    let mut b = setup().await?;
    let mut sam = b.sam().await?;
    let alex = b.alex_id();

    // Seed a real shared ancestor + family_conflict review item on Alex's profile.
    let mut conn = b.env.pool().acquire().await?;
    let household: Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(alex)
        .fetch_one(&mut *conn)
        .await?;
    let mut member = ownhealth_core::family::MemberIn::new(alex, "GGRFTH");
    member.display_name = Some("Synthetic Preview Ancestor".into());
    member.deceased = true;
    member.death_date = Some("1955".into());
    let mut src = SrcIn::manual(Some(b.env.user("alex")));
    src.profile_id = Some(alex);
    let created = ownhealth_core::family::ancestors::create(
        &mut conn,
        &member,
        &SrcRef::New(src),
        "person",
        Some(b.env.user("alex")),
    )
    .await?;
    let ancestor: Uuid = sqlx::query_scalar("select ancestor_id from family_member where id = $1")
        .bind(created.id)
        .fetch_one(&mut *conn)
        .await?;
    let item_id = ownhealth_core::review::create_item(
        &mut conn,
        &ownhealth_core::review::ReviewItemIn {
            kind: "family_conflict".into(),
            household_id: Some(household),
            profile_id: Some(alex),
            payload: json!({"ancestor_id": ancestor}),
            ..ownhealth_core::review::ReviewItemIn::default()
        },
    )
    .await?;
    drop(conn);

    // With an ordinary grant (guardian with read:records), preview returns 200 and shows the ancestor.
    b.grant_sam("guardian", &["read:records"]).await?;
    let ok = sam.get(&format!("/api/review/{item_id}/family-preview")).await?;
    assert_eq!(
        ok.status, 200,
        "ordinary grant should reach family-preview: {:?}",
        ok.json
    );
    assert_eq!(
        ok.json["ancestor_id"],
        json!(ancestor),
        "ordinary grant should see preview data: {:?}",
        ok.json
    );

    // When Sam's own grant lacks read:records and emergency access supplies read:records,
    // the preview must stay unavailable (emergency access never opens shared relatives).
    b.grant_sam("guardian", &[]).await?;
    let _req = b.open_for(b.env.user("sam"), &mut sam, json!(["read:records"])).await?;
    let denied = sam.get(&format!("/api/review/{item_id}/family-preview")).await?;
    assert!(
        denied.status == 403 || denied.status == 404 || denied.json["unavailable"] == json!(true),
        "emergency access must not open family-preview: status={} body={:?}",
        denied.status,
        denied.json
    );
    Ok(())
}
