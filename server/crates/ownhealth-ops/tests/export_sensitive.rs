//! The archive of a caller who may not read every sensitive record (issue 538): it holds none of
//! them, and nothing in it tells that one was left out.

use std::collections::BTreeMap;
use std::io::{Cursor, Read};

use ownhealth_core::access::{Principal, all_scopes, effective_permission, set_genome_switches};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::blobs::{BlobOwner, BlobStore};
use ownhealth_core::dedup::{NearDuplicate, flag_near_duplicate};
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
use ownhealth_core::provenance::{SrcIn, SrcRef, create_src};
use ownhealth_core::testing::TestDb;
use ownhealth_ops::export::{ExportReach, export_profile_for};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

type R = anyhow::Result<()>;

/// Every scope an ordinary guardian has, without `read:sensitive`.
const PLAIN: [&str; 5] = [
    "read:summary",
    "read:labs",
    "read:vitals",
    "read:records",
    "read:genome",
];

struct Env {
    db: TestDb,
    _dir: tempfile::TempDir,
    blobs: BlobStore,
    family: Family,
    pid: Uuid,
}

/// Every entry of one archive, its lines sorted. The manifest keeps what it says of the content: the
/// counts and the entry names.
type Archive = BTreeMap<String, Vec<String>>;

impl Env {
    async fn new() -> anyhow::Result<Env> {
        let db = TestDb::new().await?;
        let dir = tempfile::tempdir()?;
        let blobs = BlobStore::new(dir.path())?;
        let mut c = db.pool.acquire().await?;
        let family = create_rivera_family(&mut c, "Rivera (sensitive export)").await?;
        let pid = family.profile("carmen");
        drop(c);
        Ok(Env {
            db,
            _dir: dir,
            blobs,
            family,
            pid,
        })
    }

    /// What the export route gives a guardian of carmen with `categories`.
    async fn guardian(&self, categories: &[&str]) -> anyhow::Result<ExportReach> {
        let mut c = self.db.pool.acquire().await?;
        let alex = self.family.user("alex");
        sqlx::query(
            "update profile_grant set role = 'guardian', categories = $3 where user_id = $1 and profile_id = $2",
        )
        .bind(alex)
        .bind(self.pid)
        .bind(categories)
        .execute(&mut *c)
        .await?;
        drop(c);
        self.reach().await
    }

    /// What the export route gives alex on this profile with the grant and the switches as they are.
    async fn reach(&self) -> anyhow::Result<ExportReach> {
        let mut c = self.db.pool.acquire().await?;
        let alex = Principal::session(self.family.user("alex"), self.family.household_id);
        let perm = effective_permission(&mut c, &alex, self.pid).await?;
        assert!(perm.can_manage(), "the route exports for a manager only");
        Ok(ExportReach::of(&perm))
    }

    /// Set the switches that show sensitive genome data in the app and to agents.
    async fn genome_switches(&self, ui: bool, agents: bool) -> R {
        let mut c = self.db.pool.acquire().await?;
        set_genome_switches(&mut c, self.pid, Some(ui), Some(agents)).await?;
        Ok(())
    }

    /// What the manifest says was left out.
    async fn left_out(&self, reach: ExportReach) -> anyhow::Result<Value> {
        let mut c = self.db.pool.acquire().await?;
        let mut out = Cursor::new(Vec::new());
        let manifest = export_profile_for(&mut c, &self.blobs, self.pid, &mut out, "zip", reach).await?;
        Ok(manifest["left_out"].clone())
    }

    async fn archive(&self, reach: ExportReach) -> anyhow::Result<Archive> {
        let mut out = Cursor::new(Vec::new());
        let mut c = self.db.pool.acquire().await?;
        let manifest = export_profile_for(&mut c, &self.blobs, self.pid, &mut out, "zip", reach).await?;
        let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
        let mut entries = Archive::new();
        for i in 0..zip.len() {
            let mut file = zip.by_index(i)?;
            let name = file.name()?.into_owned();
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            if name != "export-manifest.json" {
                let mut lines: Vec<String> = String::from_utf8_lossy(&bytes).lines().map(str::to_string).collect();
                lines.sort();
                entries.insert(name, lines);
            }
        }
        let paths: Vec<&Value> = manifest["files"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|file| &file["path"])
            .collect();
        entries.insert(
            "manifest".into(),
            vec![
                manifest["counts"].to_string(),
                json!(paths).to_string(),
                manifest["missing_blobs"].to_string(),
            ],
        );
        Ok(entries)
    }

    async fn src(&self, c: &mut PgConnection, import_ref: &str) -> anyhow::Result<String> {
        let src = SrcIn {
            profile_id: Some(self.pid),
            import_ref: Some(import_ref.into()),
            ..SrcIn::new("fhir_import")
        };
        Ok(create_src(c, &src).await?)
    }

    async fn device_file(&self, c: &mut PgConnection, name: &str) -> anyhow::Result<Uuid> {
        let body = format!("Synthetic device bytes {name}.");
        let sha = self.blobs.put_bytes(BlobOwner::Reference, body.as_bytes())?;
        let new = NewDocument {
            filename: Some(name),
            doc_type: Some("wearables"),
            ..NewDocument::upload(
                self.family.household_id,
                Some(self.pid),
                &sha,
                "text/plain",
                body.len() as i64,
            )
        };
        Ok(create_document(c, &new).await?.id)
    }

    /// A source that cites `document`.
    async fn src_of(&self, c: &mut PgConnection, document: Uuid) -> anyhow::Result<String> {
        let src = SrcIn {
            profile_id: Some(self.pid),
            document_id: Some(document),
            import_ref: Some(format!("line/{}", Uuid::new_v4())),
            ..SrcIn::new("fhir_import")
        };
        Ok(create_src(c, &src).await?)
    }

    /// One row of a clinical table, by its own insert.
    async fn row(&self, c: &mut PgConnection, table: &str, fields: Value) -> anyhow::Result<Uuid> {
        let mut row = fields;
        let src = self.src(&mut *c, &format!("{table}/{}", Uuid::new_v4())).await?;
        row["profile_id"] = json!(self.pid);
        if row.get("src_id").is_none() {
            row["src_id"] = json!(src);
        }
        let columns: Vec<String> = row
            .as_object()
            .into_iter()
            .flatten()
            .map(|(column, _)| format!("\"{column}\""))
            .collect();
        let columns = columns.join(", ");
        Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "insert into {table} ({columns}) select {columns} from jsonb_populate_record(null::{table}, $1) returning id"
        )))
        .bind(row)
        .fetch_one(c)
        .await?)
    }

    async fn audit(&self, c: &mut PgConnection, kind: &str, ids: &[Uuid], args: &str) -> R {
        write_audit(
            c,
            &AuditEvent {
                profile_id: Some(self.pid),
                resource_type: Some(kind.into()),
                resource_ids: Some(ids.iter().map(Uuid::to_string).collect()),
                args_summary: Some(args.into()),
                ..AuditEvent::new("user", "ui", "read")
            },
        )
        .await?;
        Ok(())
    }

    async fn review(&self, c: &mut PgConnection, payload: Value) -> R {
        sqlx::query(
            "insert into review_item (household_id, profile_id, kind, payload) values ($1, $2, 'fhir_unmapped', $3)",
        )
        .bind(self.family.household_id)
        .bind(self.pid)
        .bind(payload)
        .execute(c)
        .await?;
        Ok(())
    }
}

/// The entries that differ, for a failure message.
fn difference(before: &Archive, after: &Archive) -> Vec<String> {
    let mut out = Vec::new();
    for name in before
        .keys()
        .chain(after.keys().filter(|name| !before.contains_key(*name)))
    {
        let (old, new) = (before.get(name), after.get(name));
        if old != new {
            let old = old.cloned().unwrap_or_default();
            let added: Vec<String> = new
                .into_iter()
                .flatten()
                .filter(|l| !old.contains(l))
                .cloned()
                .collect();
            out.push(format!("{name}: {added:?}"));
        }
    }
    out
}

fn text(archive: &Archive) -> String {
    archive
        .iter()
        .map(|(name, lines)| format!("{name}\n{}\n", lines.join("\n")))
        .collect()
}

/// Issue 538: a guardian without read:sensitive got the recorded pregnancies.
#[tokio::test]
async fn a_guardian_without_read_sensitive_exports_no_pregnancy_and_no_hint_of_one() -> R {
    let e = Env::new().await?;
    let guardian = e.guardian(&PLAIN).await?;
    let before = e.archive(guardian).await?;
    for word in ["pregnancy", "EpisodeOfCare"] {
        assert!(
            !text(&before).contains(word),
            "the archive names {word} with none recorded"
        );
    }

    let mut c = e.db.pool.acquire().await?;
    let episode = log::add(
        &mut c,
        kinds::PREGNANCY_EPISODE,
        e.pid,
        json!({"start_on": "2026-03-01", "estimated_due_on": "2026-12-06", "note": "Synthetic secret"})
            .as_object()
            .expect("object"),
        &[],
        &SrcRef::New(SrcIn::manual(None)),
        &WriteOptions::new("person", true),
    )
    .await?;
    e.audit(&mut c, "pregnancy_episode", &[episode.id], "action=add")
        .await?;
    e.audit(&mut c, "profile", &[], "record_kind=pregnancy_episode;rows=1")
        .await?;
    e.review(
        &mut c,
        json!({"projection": "health_log", "record_kind": "pregnancy_episode", "fields": {}}),
    )
    .await?;
    drop(c);

    let after = e.archive(guardian).await?;
    assert_eq!(difference(&before, &after), Vec::<String>::new(), "the pregnancy shows");
    let full = e.archive(ExportReach::FULL).await?;
    assert_eq!(full["ownhealth/pregnancy_episode.ndjson"].len(), 1);
    assert_eq!(full["fhir/EpisodeOfCare.ndjson"].len(), 1);
    // with read:sensitive the guardian gets what the owner's rule gives
    let reads = e.guardian(&[&PLAIN[..], &["read:sensitive"]].concat()).await?;
    assert_eq!(e.archive(reads).await?["ownhealth/pregnancy_episode.ndjson"].len(), 1);
    Ok(())
}

/// A decision about a claim gap holds the day of a claim, and the claims need read:sensitive.
#[tokio::test]
async fn a_decision_about_a_claim_gap_stays_out_of_an_export_without_read_sensitive() -> R {
    let e = Env::new().await?;
    let guardian = e.guardian(&PLAIN).await?;
    let decide = "insert into prevention_decision (profile_id, item_key, kind, reason) values ($1, $2, 'dismiss', $3)";
    // the control: another gap's decision is in both archives
    sqlx::query(decide)
        .bind(e.pid)
        .bind("gap:visit:2025-10-02:00000000")
        .bind("Synthetic open reason")
        .execute(&e.db.pool)
        .await?;
    let before = e.archive(guardian).await?;
    assert!(text(&before).contains("Synthetic open reason"));
    sqlx::query(decide)
        .bind(e.pid)
        .bind("gap:claim:2025-11-10")
        .bind("Synthetic claim reason")
        .execute(&e.db.pool)
        .await?;
    let after = e.archive(guardian).await?;
    assert_eq!(difference(&before, &after), Vec::<String>::new(), "the claim shows");
    let reads = e.guardian(&[&PLAIN[..], &["read:sensitive"]].concat()).await?;
    assert_eq!(e.archive(reads).await?["ownhealth/prevention_decision.ndjson"].len(), 2);
    Ok(())
}

/// Every record type with a privacy label: the archive with sensitive rows equals the one without.
#[tokio::test]
async fn an_export_without_read_sensitive_holds_no_sensitive_record_and_no_hint_of_one() -> R {
    let e = Env::new().await?;
    let guardian = e.guardian(&PLAIN).await?;
    // (table, its fields), each seeded plain and then sensitive
    let seeds = [
        (
            "allergy",
            json!({"substance": "Synthetic secret allergy", "fhir": {"resourceType": "AllergyIntolerance", "note": [{"text": "Synthetic secret allergy"}]}}),
        ),
        (
            "condition",
            json!({"text": "Synthetic secret condition", "fhir": {"resourceType": "Condition", "id": "c-7", "code": {"text": "Synthetic secret condition"}}}),
        ),
        (
            "encounter",
            json!({"reason_text": "Synthetic secret visit", "fhir": {
            "resourceType": "Encounter", "reasonCode": [{"text": "Synthetic secret encounter"}]}}),
        ),
        (
            "immunization",
            json!({"vaccine": "Synthetic secret immunization", "fhir": {"resourceType": "Immunization", "note": [{"text": "Synthetic secret immunization"}]}}),
        ),
        (
            "medication_statement",
            json!({"name": "Synthetic secret medication_statement",
            "fhir": {"resourceType": "MedicationStatement", "note": [{"text": "Synthetic secret medication_statement"}]}}),
        ),
        (
            "procedure",
            json!({"text": "Synthetic secret procedure", "fhir": {"resourceType": "Procedure", "note": [{"text": "Synthetic secret procedure"}]}}),
        ),
        (
            "appointment",
            json!({"title": "Synthetic secret appointment", "starts_at": "2026-05-01T10:00:00Z"}),
        ),
        (
            "care_directive",
            json!({"title": "Directive", "body": "Synthetic secret care_directive"}),
        ),
        (
            "supplement_plan",
            json!({"name": "Synthetic secret supplement_plan", "decision": "planned"}),
        ),
        (
            "dose_event",
            json!({"medicine": "Synthetic secret dose_event", "dose_state": "taken",
            "occurred_at": "2026-05-01T10:00:00Z"}),
        ),
        (
            "note",
            json!({"kind": "journal", "author_kind": "person", "body": "Synthetic secret note"}),
        ),
        (
            "family_member",
            json!({"relationship": "MTH", "display_name": "Synthetic secret family_member",
            "conditions": [], "fhir": {"resourceType": "FamilyMemberHistory", "name": "Synthetic secret family_member"}}),
        ),
        (
            "observation",
            json!({"category": "laboratory", "source_kind": "clinical", "printed_name": "Synthetic", "alias_group": "synthetic_secret",
            "printed_value": "1", "derivation_version": "test", "accepted_by": "person", "effective_at": "2026-05-01T10:00:00Z",
            "fhir": {"resourceType": "Observation", "code": {"text": "Synthetic secret observation"}}}),
        ),
    ];
    let mut c = e.db.pool.acquire().await?;
    let labelled = |mut row: Value, labels: &[&str]| {
        row["sensitivity"] = json!(labels);
        row
    };
    for (table, fields) in &seeds {
        let plain: Value = serde_json::from_str(&fields.to_string().replace("secret", "plain").replace("c-7", "c-8"))?;
        e.row(&mut c, table, labelled(plain, &[])).await?;
    }
    let visit = json!({"fhir": {"resourceType": "Encounter", "reasonReference": [{"reference": "Condition/c-8"}]}});
    e.row(&mut c, "encounter", labelled(visit, &[])).await?;
    let before = e.archive(guardian).await?;
    for (table, _) in &seeds {
        assert!(
            text(&before).contains(&format!("Synthetic plain {table}")),
            "{table} is not exported at all"
        );
    }

    let mut ids = Vec::new();
    for (table, fields) in &seeds {
        let id = e
            .row(&mut c, table, labelled(fields.clone(), &["mental_health"]))
            .await?;
        e.audit(&mut c, table, &[id], "action=open").await?;
        ids.push(id);
    }
    // what names a hidden record goes with it: a proposal about one, another source of one, a note
    // attached to one, and a held record that is sensitive itself
    e.review(
        &mut c,
        json!({"record": {"text": "Synthetic secret held", "sensitivity": ["mental_health"]}}),
    )
    .await?;
    e.review(&mut c, json!({"about": ids[1]})).await?;
    let printed_twice = e.src(&mut c, "Condition/again").await?;
    sqlx::query(
        "insert into archive_record_source (src_id, profile_id, record_kind, record_id) values ($1, $2, 'condition', $3)",
    )
    .bind(&printed_twice)
    .bind(e.pid)
    .bind(ids[1])
    .execute(&mut *c)
    .await?;
    let cited: String = sqlx::query_scalar("select src_id from condition where id = $1")
        .bind(ids[1])
        .fetch_one(&mut *c)
        .await?;
    let first = json!({"kind": "journal", "author_kind": "person", "body": "Synthetic secret first comment",
        "status": "superseded", "status_reason": "corrected"});
    let first = e.row(&mut c, "note", labelled(first, &[])).await?;
    let comment = json!({"kind": "journal", "author_kind": "person", "attach_to": cited, "supersedes": first,
        "body": "Synthetic secret comment"});
    let comment = e.row(&mut c, "note", labelled(comment, &[])).await?;
    let quoted = e.src(&mut c, "quote").await?;
    sqlx::query(
        "insert into note_quote (note_id, position, src_id, page_no, quoted_text) values ($1, 0, $2, 1, 'Synthetic quote')",
    )
    .bind(comment)
    .bind(&quoted)
    .execute(&mut *c)
    .await?;
    drop(c);

    let after = e.archive(guardian).await?;
    assert_eq!(
        difference(&before, &after),
        Vec::<String>::new(),
        "a sensitive record shows"
    );
    let full = text(&e.archive(ExportReach::FULL).await?);
    for (table, _) in &seeds {
        assert!(
            full.contains(&format!("Synthetic secret {table}")),
            "{table}: the full archive lacks it"
        );
    }
    assert!(full.contains(&printed_twice) && full.contains(&quoted) && full.contains("Synthetic secret comment"));
    Ok(())
}

/// A record that became sensitive hides its earlier version too. A record the caller may read stays,
/// and its link to a hidden one reads as no link, in its row and in its FHIR form.
#[tokio::test]
async fn an_earlier_version_and_a_link_tell_nothing_of_a_sensitive_record() -> R {
    let e = Env::new().await?;
    let guardian = e.guardian(&PLAIN).await?;
    let mut c = e.db.pool.acquire().await?;
    let condition = async |c: &mut PgConnection,
                           text: &str,
                           supersedes: Option<Uuid>,
                           status: &str,
                           labels: &[&str]| {
        let row = json!({
            "id": Uuid::new_v4(), "text": text, "status": status, "supersedes": supersedes, "sensitivity": labels,
            "status_reason": (status == "superseded").then_some("corrected"),
            "clinical_status": "active", "verification_status": "confirmed", "accepted_by": "person",
            "recorded_at": "2026-05-02T10:00:00Z", "fhir": {"resourceType": "Condition", "id": "c-7", "code": {"text": text}},
        });
        e.row(c, "condition", row).await
    };
    let old = condition(&mut *c, "Synthetic earlier wording", None, "superseded", &[]).await?;
    let new = condition(
        &mut *c,
        "Synthetic secret wording",
        Some(old),
        "current",
        &["reproductive"],
    )
    .await?;
    let encounter = |labels: &[&str], fhir: Value| {
        json!({"id": Uuid::new_v4(), "status": "current", "sensitivity": labels, "accepted_by": "person",
            "recorded_at": "2026-05-02T10:00:00Z", "fhir": fhir})
    };
    let hidden_visit = e
        .row(
            &mut c,
            "encounter",
            encounter(&["mental_health"], json!({"resourceType": "Encounter"})),
        )
        .await?;
    let open_visit = json!({
        "resourceType": "Encounter", "id": "open-visit",
        "reasonReference": [{"reference": "Condition/c-7"}], "reasonCode": [{"text": "Synthetic open visit"}],
    });
    e.row(&mut c, "encounter", encounter(&[], open_visit)).await?;
    let journal = |body: &str, link: Value| {
        let mut row = json!({"id": Uuid::new_v4(), "kind": "journal", "author_kind": "person", "body": body,
            "status": "current", "sensitivity": [], "recorded_at": "2026-05-02T10:00:00Z"});
        for (key, value) in link.as_object().into_iter().flatten() {
            row[key] = value.clone();
        }
        row
    };
    e.row(
        &mut c,
        "note",
        journal("Synthetic linked note", json!({"visit_id": hidden_visit})),
    )
    .await?;
    // a label a person took off: the earlier version stays sensitive, the later one opens
    let mut closed = journal("Synthetic secret draft", json!({"sensitivity": ["mental_health"]}));
    closed["status"] = json!("superseded");
    closed["status_reason"] = json!("corrected");
    let closed = e.row(&mut c, "note", closed).await?;
    e.row(
        &mut c,
        "note",
        journal("Synthetic opened note", json!({"supersedes": closed})),
    )
    .await?;
    drop(c);

    let archive = e.archive(guardian).await?;
    let all = text(&archive);
    for (what, trace) in [
        ("the sensitive version", new.to_string()),
        ("its earlier version", old.to_string()),
        ("its earlier wording", "Synthetic earlier wording".into()),
        ("its FHIR id", "Condition/c-7".into()),
        ("the hidden visit", hidden_visit.to_string()),
        ("the hidden note", closed.to_string()),
        ("any hidden text", "Synthetic secret".into()),
    ] {
        assert!(!all.contains(&trace), "{what} shows: {trace}");
    }
    let notes: Vec<Value> = archive["ownhealth/note.ndjson"]
        .iter()
        .map(|line| serde_json::from_str(line))
        .collect::<Result<_, _>>()?;
    let note = |body: &str| notes.iter().find(|n| n["body"] == body).cloned().unwrap_or_default();
    assert_eq!(note("Synthetic linked note")["visit_id"], Value::Null, "{notes:?}");
    assert_eq!(
        note("Synthetic linked note")["status"],
        "current",
        "the linked note is gone: {notes:?}"
    );
    assert_eq!(note("Synthetic opened note")["supersedes"], Value::Null, "{notes:?}");
    assert_eq!(
        note("Synthetic opened note")["status"],
        "current",
        "the opened note is gone: {notes:?}"
    );
    assert!(all.contains("Synthetic open visit"), "the open visit is gone");
    let full = text(&e.archive(ExportReach::FULL).await?);
    for trace in [
        hidden_visit.to_string(),
        closed.to_string(),
        "Synthetic earlier wording".into(),
        "Synthetic secret wording".into(),
    ] {
        assert!(full.contains(&trace), "the full archive lacks {trace}");
    }
    assert!(full.contains("Condition/c-7"));
    Ok(())
}

/// A file that holds a sensitive record stays out, by the rule of the file's own route. A record read
/// from it that is not sensitive stays, without its place in the file.
#[tokio::test]
async fn a_file_with_a_sensitive_record_stays_out_of_an_export_without_read_sensitive() -> R {
    let e = Env::new().await?;
    let guardian = e.guardian(&PLAIN).await?;
    let mut c = e.db.pool.acquire().await?;
    let mut docs = Vec::new();
    for (name, labels) in [("open.txt", &[][..]), ("closed.txt", &["mental_health"][..])] {
        let body = format!("Synthetic letter {name}");
        let sha = e.blobs.put_bytes(BlobOwner::Reference, body.as_bytes())?;
        let doc = create_document(
            &mut c,
            &NewDocument {
                filename: Some(name),
                ..NewDocument::upload(
                    e.family.household_id,
                    Some(e.pid),
                    &sha,
                    "text/plain",
                    body.len() as i64,
                )
            },
        )
        .await?
        .id;
        for (text, labels) in [("open", &[][..]), ("labelled", labels)] {
            let src = SrcIn {
                profile_id: Some(e.pid),
                document_id: Some(doc),
                page_no: Some(1),
                label: Some(format!("Synthetic label {name}")),
                import_ref: Some(format!("letter#{text}")),
                ..SrcIn::new("fhir_import")
            };
            let src = create_src(&mut c, &src).await?;
            let text = format!("Synthetic {text} diagnosis of {name}");
            let row = json!({
                "id": Uuid::new_v4(), "src_id": src, "text": text, "status": "current", "sensitivity": labels,
                "clinical_status": "active", "verification_status": "confirmed", "accepted_by": "person",
                "recorded_at": "2026-05-02T10:00:00Z", "fhir": {"resourceType": "Condition", "code": {"text": text}},
            });
            e.row(&mut c, "condition", row).await?;
        }
        docs.push(doc);
    }
    drop(c);
    let all = text(&e.archive(guardian).await?);
    assert!(all.contains("Synthetic letter open.txt") && all.contains(&docs[0].to_string()));
    for trace in [
        "Synthetic letter closed.txt".to_string(),
        "Synthetic label closed.txt".into(),
        "Synthetic labelled diagnosis of closed.txt".into(),
        docs[1].to_string(),
    ] {
        assert!(!all.contains(&trace), "the closed file shows: {trace}");
    }
    assert!(
        all.contains("Synthetic open diagnosis of closed.txt"),
        "a readable record is gone"
    );
    assert!(text(&e.archive(ExportReach::FULL).await?).contains("Synthetic letter closed.txt"));
    Ok(())
}

/// A device file that holds a sensitive activity result needs the wearables scope for it. A row that
/// names a file left out keeps its place without the link.
#[tokio::test]
async fn a_device_file_with_a_sensitive_result_needs_its_own_scope_in_an_export() -> R {
    let e = Env::new().await?;
    let mut c = e.db.pool.acquire().await?;
    let mut docs = Vec::new();
    for (name, labels) in [("steps.txt", &[][..]), ("closed-steps.txt", &["sexual_health"][..])] {
        let body = format!("Synthetic device file {name}");
        let sha = e.blobs.put_bytes(BlobOwner::Reference, body.as_bytes())?;
        let doc = create_document(
            &mut c,
            &NewDocument {
                filename: Some(name),
                doc_type: Some("wearables"),
                ..NewDocument::upload(
                    e.family.household_id,
                    Some(e.pid),
                    &sha,
                    "text/plain",
                    body.len() as i64,
                )
            },
        )
        .await?
        .id;
        let row = json!({
            "id": Uuid::new_v4(), "category": "activity", "source_kind": "device", "printed_name": name,
            "alias_group": name, "printed_value": "1", "derivation_version": "test", "document_id": doc,
            "effective_at": "2026-05-01T10:00:00Z", "accepted_by": "person", "sensitivity": labels,
            "fhir": {"resourceType": "Observation", "code": {"text": name}},
        });
        e.row(&mut c, "observation", row).await?;
        sqlx::query(
            "insert into prevention_decision (profile_id, item_key, kind, document_id) values ($1, $2, 'done', $3)",
        )
        .bind(e.pid)
        .bind(name)
        .bind(doc)
        .execute(&mut *c)
        .await?;
        docs.push(doc);
    }
    drop(c);
    let no_wearables = e.guardian(&["read:summary", "read:records", "read:sensitive"]).await?;
    let archive = e.archive(no_wearables).await?;
    let all = text(&archive);
    assert!(all.contains("Synthetic device file steps.txt") && all.contains(&docs[0].to_string()));
    assert!(
        !all.contains("Synthetic device file closed-steps.txt"),
        "the closed file shows"
    );
    assert!(!all.contains(&docs[1].to_string()), "a link names the closed file");
    assert_eq!(
        archive["ownhealth/prevention_decision.ndjson"].len(),
        2,
        "a decision is gone"
    );
    let reads = e
        .guardian(&["read:summary", "read:records", "read:wearables", "read:sensitive"])
        .await?;
    assert!(text(&e.archive(reads).await?).contains("Synthetic device file closed-steps.txt"));
    Ok(())
}

/// A device file with a sensitive result, committed or held, or with a part nobody read, closes to a
/// caller without the wearables scope, and no document or proposal that stays names it.
#[tokio::test]
async fn every_sensitive_device_file_and_each_link_to_it_stays_out_without_its_scope() -> R {
    let e = Env::new().await?;
    let mut c = e.db.pool.acquire().await?;
    let mut docs = Vec::new();
    for name in ["open", "vital", "held", "unread", "flagged"] {
        docs.push(e.device_file(&mut c, name).await?);
    }
    let &[open, vital, held, unread, flagged] = docs.as_slice() else {
        anyhow::bail!("five files");
    };
    let row = json!({
        "id": Uuid::new_v4(), "category": "vital-signs", "source_kind": "device", "printed_name": "Synthetic vital",
        "alias_group": "vital", "printed_value": "1", "derivation_version": "test", "document_id": vital,
        "effective_at": "2026-05-01T10:00:00Z", "accepted_by": "person", "sensitivity": ["sexual_health"],
        "fhir": {"resourceType": "Observation", "code": {"text": "Synthetic vital"}},
    });
    e.row(&mut c, "observation", row).await?;
    let review = "insert into review_item (household_id, profile_id, kind, payload, document_id, context_documents) \
                  values ($1, $2, $3, $4, $5, $6)";
    let payload = json!({"observation": {"category": "activity", "sensitivity": ["sexual_health"]}});
    let proposal = json!({"text": "Synthetic proposal"});
    let change = json!({"text": "Synthetic change"});
    for (kind, payload, document, read) in [
        ("candidate_row", payload, Some(held), None),
        ("agent_proposal", proposal, None, Some(vec![open, vital])),
        ("mcp_change", change, None, Some(vec![open, vital])),
    ] {
        sqlx::query(review)
            .bind(e.family.household_id)
            .bind(e.pid)
            .bind(kind)
            .bind(payload)
            .bind(document)
            .bind(read)
            .execute(&mut *c)
            .await?;
    }
    sqlx::query("update document set flags = flags || '{\"unprojected\": {\"Basic\": 1}}' where id = $1")
        .bind(unread)
        .execute(&mut *c)
        .await?;
    sqlx::query("update document set flags = flags || '{\"sensitive\": true}' where id = $1")
        .bind(flagged)
        .execute(&mut *c)
        .await?;
    sqlx::query(
        "update document set supersedes_document = $2, derived_from = $3, near_duplicate_of = $4 where id = $1",
    )
    .bind(open)
    .bind(vital)
    .bind(held)
    .bind(unread)
    .execute(&mut *c)
    .await?;
    drop(c);
    let no_wearables = e.guardian(&["read:summary", "read:records", "read:sensitive"]).await?;
    let archive = e.archive(no_wearables).await?;
    let all = text(&archive);
    assert!(all.contains("Synthetic device bytes open."), "the open file is gone");
    for (name, id) in [
        ("vital", vital),
        ("held", held),
        ("unread", unread),
        ("flagged", flagged),
    ] {
        let bytes = format!("Synthetic device bytes {name}.");
        assert!(!all.contains(&bytes), "the closed file shows: {name}");
        assert!(!all.contains(&id.to_string()), "a link names the closed file: {name}");
    }
    let items: Vec<Value> = archive["ownhealth/review_item.ndjson"]
        .iter()
        .map(|line| serde_json::from_str(line))
        .collect::<Result<_, _>>()?;
    let shown: Vec<(&Value, &Value)> = items
        .iter()
        .map(|item| (&item["kind"], &item["context_documents"]))
        .collect();
    assert_eq!(
        shown,
        [(&json!("agent_proposal"), &json!([open]))],
        "the proposal stays, the change goes"
    );
    let reads = e
        .guardian(&[
            "read:summary",
            "read:records",
            "read:vitals",
            "read:wearables",
            "read:sensitive",
        ])
        .await?;
    let full = text(&e.archive(reads).await?);
    for name in ["open", "vital", "held", "unread", "flagged"] {
        assert!(
            full.contains(&format!("Synthetic device bytes {name}.")),
            "missing: {name}"
        );
    }
    assert!(full.contains("Synthetic change"));
    Ok(())
}

/// A closed file's id leaves every place of a row that stays, not only the columns that link files:
/// what a proposal was based on, the export an ECG came with, the source line of a value. A proposed
/// change that names one goes, also an older one that kept the label only in its draft.
#[tokio::test]
async fn no_part_of_a_row_names_a_closed_file() -> R {
    let e = Env::new().await?;
    let mut c = e.db.pool.acquire().await?;
    let open = e.device_file(&mut c, "open").await?;
    let closed = e.device_file(&mut c, "closed").await?;
    sqlx::query("update document set flags = flags || '{\"unprojected\": {\"Basic\": 1}}' where id = $1")
        .bind(closed)
        .execute(&mut *c)
        .await?;
    sqlx::query("update document set flags = flags || jsonb_build_object('parent_document', $2::text) where id = $1")
        .bind(open)
        .bind(closed)
        .execute(&mut *c)
        .await?;
    let line = SrcIn {
        profile_id: Some(e.pid),
        document_id: Some(closed),
        page_no: Some(7),
        label: Some("Synthetic place".into()),
        import_ref: Some(format!("export.xml#{closed}")),
        ..SrcIn::new("fhir_import")
    };
    let line = create_src(&mut c, &line).await?;
    let handle = |id: Uuid| format!("doc_2026-05-01_{}", &id.simple().to_string()[..8]);
    let label = |id: Uuid| json!({"text": "Synthetic change", "draft": {"fields": {"label_document_id": id}}});
    let based_on = json!([
        open,
        closed,
        handle(open),
        handle(closed),
        "record_document_synthetic",
        line
    ]);
    let proposal = json!({
        "based_on": based_on,
        "text": format!("Read {closed}, record_document_synthetic and more"),
    });
    // a relative's change says in `required_documents` which file its handle means
    let attached = json!({
        "text": "Synthetic attachment",
        "required_documents": [open],
        "draft": {"fields": {"attach_document_ids": ["record_document_synthetic"]}},
    });
    let keyed =
        json!({"text": "Synthetic keyed", "draft": {"fields": {"label_document_id": "record_document_synthetic"}}});
    for (kind, payload, read) in [
        ("agent_proposal", proposal, Some(vec![closed])),
        ("mcp_change", label(open), None),
        ("mcp_change", label(closed), None),
        ("mcp_change", keyed, None),
        ("mcp_change", attached.clone(), None),
    ] {
        sqlx::query(
            "insert into review_item (household_id, profile_id, kind, payload, context_documents) \
             values ($1, $2, $3, $4, $5)",
        )
        .bind(e.family.household_id)
        .bind(e.pid)
        .bind(kind)
        .bind(payload)
        .bind(read)
        .execute(&mut *c)
        .await?;
    }
    let resource = json!({"resourceType": "Condition", "note": [{"text": format!("See {closed}.")}]});
    let condition = json!({"text": "Synthetic condition", "fhir": resource});
    e.row(&mut c, "condition", condition).await?;
    sqlx::query(
        "insert into state_snapshot (profile_id, as_of, rules_version, rules_sha256, derivation_version, state_hash, body) \
         values ($1, '2026-05-01', 'test', decode('00', 'hex'), 'test', decode('00', 'hex'), $2)",
    )
    .bind(e.pid)
    .bind(json!({"read": [closed, open]}))
    .execute(&mut *c)
    .await?;
    let named = e.device_file(&mut c, "copy").await?;
    sqlx::query("update document set filename = $2 where id = $1")
        .bind(named)
        .bind(format!("copy-{closed}.txt"))
        .execute(&mut *c)
        .await?;
    drop(c);
    let rows = |archive: &Archive, table: &str| -> anyhow::Result<Vec<Value>> {
        Ok(archive[&format!("ownhealth/{table}.ndjson")]
            .iter()
            .map(|line| serde_json::from_str(line))
            .collect::<Result<_, _>>()?)
    };
    let no_wearables = e.guardian(&["read:summary", "read:records", "read:sensitive"]).await?;
    let archive = e.archive(no_wearables).await?;
    let all = text(&archive);
    for name in [closed.to_string(), handle(closed)] {
        let named: Vec<&str> = all.lines().filter(|line| line.contains(&name)).collect();
        assert_eq!(named, Vec::<&str>::new(), "a line names the closed file");
    }
    let mut items = rows(&archive, "review_item")?;
    items.sort_by_key(|item| item["kind"].to_string());
    assert_eq!(items.len(), 3, "one proposal and two changes stay: {items:?}");
    assert_eq!(items[0]["payload"]["based_on"], json!([open, handle(open), line]));
    assert_eq!(items[0]["payload"]["text"], "Read ,  and more");
    assert_eq!(items[0]["context_documents"], Value::Null);
    for change in [label(open), attached] {
        assert!(
            items[1..].iter().any(|item| item["payload"] == change),
            "gone: {change}"
        );
    }
    assert_eq!(rows(&archive, "state_snapshot")?[0]["body"], json!({"read": [open]}));
    let files = rows(&archive, "document")?;
    let flags = files
        .iter()
        .find(|row| row["id"] == json!(open))
        .map(|row| &row["flags"]);
    let flags = flags.ok_or_else(|| anyhow::anyhow!("the open file is gone"))?;
    assert_eq!(flags.get("parent_document"), None, "an empty key tells of the export");
    assert!(
        files.iter().any(|row| row["id"] == json!(named)),
        "a readable file is gone"
    );
    let source = rows(&archive, "src")?
        .into_iter()
        .find(|row| row["id"] == line.as_str());
    let source = source.ok_or_else(|| anyhow::anyhow!("the source is gone"))?;
    for place in ["document_id", "page_no", "label"] {
        assert_eq!(source.get(place), None, "a place in the closed file shows: {place}");
    }
    let full = e.archive(ExportReach::FULL).await?;
    assert_eq!(rows(&full, "review_item")?.len(), 5);
    assert!(text(&full).contains(&format!("export.xml#{closed}")));
    Ok(())
}

/// A sensitive journal note read from a device file needs read:summary. Without it the file goes only
/// to a caller who reads the wearables.
#[tokio::test]
async fn a_device_file_with_a_note_the_caller_may_not_read_stays_out() -> R {
    let e = Env::new().await?;
    let mut c = e.db.pool.acquire().await?;
    let doc = e.device_file(&mut c, "noted").await?;
    let src = e.src_of(&mut c, doc).await?;
    let note = json!({"id": Uuid::new_v4(), "kind": "journal", "author_kind": "import", "src_id": src,
        "body": "Synthetic secret note", "sensitivity": ["mental_health"], "status": "current",
        "recorded_at": "2026-05-02T10:00:00Z"});
    e.row(&mut c, "note", note).await?;
    drop(c);
    let bytes = "Synthetic device bytes noted.";
    let no_summary = e.guardian(&["read:records", "read:sensitive"]).await?;
    let all = text(&e.archive(no_summary).await?);
    assert!(!all.contains("Synthetic secret note"));
    assert!(!all.contains(bytes), "the file shows the note");
    for scopes in [
        &["read:summary", "read:records", "read:sensitive"][..],
        &["read:records", "read:wearables", "read:sensitive"][..],
    ] {
        let reach = e.guardian(scopes).await?;
        assert!(text(&e.archive(reach).await?).contains(bytes), "missing for {scopes:?}");
    }
    Ok(())
}

/// The cycle import marks its own file as sensitive, and that mark follows the cycle records. A mark
/// from another import, or from a citation of another sensitive record, keeps the file closed.
#[tokio::test]
async fn the_mark_of_a_cycle_file_covers_only_its_cycle_records() -> R {
    let e = Env::new().await?;
    let mut c = e.db.pool.acquire().await?;
    let mut docs = Vec::new();
    for (day, name, mark) in [
        (1, "own", json!(true)),
        (2, "count", json!(2)),
        (3, "cited", json!(true)),
        (4, "derived", json!(true)),
    ] {
        let doc = e.device_file(&mut c, name).await?;
        docs.push(doc);
        let src = e.src_of(&mut c, doc).await?;
        let entry = json!({"id": Uuid::new_v4(), "entry_date": format!("2026-05-0{day}"), "flow": "light", "symptoms": [],
            "src_id": src, "accepted_by": "import", "status": "current", "recorded_at": "2026-05-02T10:00:00Z",
            "sensitivity": ["reproductive"]});
        e.row(&mut c, "cycle_entry", entry).await?;
        sqlx::query("update document set flags = flags || jsonb_build_object('sensitive', $2::jsonb) where id = $1")
            .bind(doc)
            .bind(mark)
            .execute(&mut *c)
            .await?;
        if name == "cited" {
            let citation = e.src_of(&mut c, doc).await?;
            sqlx::query(
                "insert into archive_record_source (src_id, profile_id, record_kind, record_id) \
                 values ($1, $2, 'condition', $3)",
            )
            .bind(&citation)
            .bind(e.pid)
            .bind(Uuid::new_v4())
            .execute(&mut *c)
            .await?;
        }
    }
    // a file derived from sensitive readings carries the same mark, and another file names it
    let derived = docs[3];
    sqlx::query(
        "with source as (insert into wearable_source (profile_id, provider, external_id) \
         values ($1, 'derived_csv', 'synthetic') returning id) \
         insert into wearable_derivation (profile_id, source_id, document_id, method_key, method_version, timezone, \
         boundary, providers, sensitive) \
         select $1, id, $2, 'synthetic', '1', 'UTC', 'day', '{oura}', true from source",
    )
    .bind(e.pid)
    .bind(derived)
    .execute(&mut *c)
    .await?;
    sqlx::query("update document set flags = flags || jsonb_build_object('parent_document', $2::text) where id = $1")
        .bind(docs[0])
        .bind(derived)
        .execute(&mut *c)
        .await?;
    drop(c);
    let no_wearables = e.guardian(&["read:summary", "read:records", "read:sensitive"]).await?;
    let all = text(&e.archive(no_wearables).await?);
    let shown = ["own", "count", "cited"].map(|name| all.contains(&format!("Synthetic device bytes {name}.")));
    assert_eq!(shown, [true, false, false], "own, count, cited");
    assert!(!all.contains(&derived.to_string()), "a file names the derived one");
    Ok(())
}

/// Emergency access reads in the app and is never exported: only the caller's own grant counts.
#[tokio::test]
async fn an_export_follows_the_own_grant_and_not_emergency_access() -> R {
    let e = Env::new().await?;
    let own = e.guardian(&PLAIN).await?;
    let mut c = e.db.pool.acquire().await?;
    let caller = Principal::session(e.family.user("alex"), e.family.household_id);
    let mut perm = effective_permission(&mut c, &caller, e.pid).await?;
    perm.break_glass = true;
    perm.scopes
        .extend(["read:sensitive", "read:wearables"].map(String::from));
    assert_eq!(ExportReach::of(&perm), own);
    assert!(!own.sensitive_labs && !own.wearables.0);
    Ok(())
}

/// Sensitive genome findings and the files that hold them need read:sensitive for the genome.
#[tokio::test]
async fn an_export_without_read_sensitive_holds_no_sensitive_genome_finding() -> R {
    let e = Env::new().await?;
    let guardian = e.guardian(&PLAIN).await?;
    let mut c = e.db.pool.acquire().await?;
    let facts = b"{\"synthetic\": \"genome facts\"}";
    let sha = e.blobs.put_bytes(BlobOwner::Profile(e.pid), facts)?;
    let src = e.src(&mut c, "genome-facts.json").await?;
    let dataset: Uuid = sqlx::query_scalar(
        "insert into genome_dataset (profile_id, sample_id, assay, facts_schema, facts_sha256, facts_blob, \
         owngenome_version, db_versions, src_id) values ($1, 'S1', 'wgs', 'ownhealth.genome-facts/v1', \
         decode($2, 'hex'), decode($2, 'hex'), '1.4.2', '{}', $3) returning id",
    )
    .bind(e.pid)
    .bind(&sha)
    .bind(&src)
    .fetch_one(&mut *c)
    .await?;
    for (fact, gene, sensitive) in [
        ("f_0000000000000001", "GENEOPEN", false),
        ("f_0000000000000002", "GENESECRET", true),
    ] {
        let src = e.src(&mut c, &format!("genome-facts.json#{fact}")).await?;
        sqlx::query(
            "insert into genome_finding (dataset_id, profile_id, fact_id, category, gene, evidence, confidence, \
             sensitive, adult_onset, src_id, fact) values ($1, $2, $3, 'acmg_sf', $4, 'E1', 'high', $5, false, $6, '{}')",
        )
        .bind(dataset)
        .bind(e.pid)
        .bind(fact)
        .bind(gene)
        .bind(sensitive)
        .bind(&src)
        .execute(&mut *c)
        .await?;
        sqlx::query("insert into genome_finding_withdrawal (profile_id, fact_id, reason) values ($1, $2, 'Synthetic')")
            .bind(e.pid)
            .bind(fact)
            .execute(&mut *c)
            .await?;
    }
    sqlx::query(
        "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, carrier, \
         old, new, release_to, alerted) values ($1, $2, 1, 'vus_resolved', 'GENESECRET', true, false, false, '{}', '{}', \
         '2026-10', false)",
    )
    .bind(e.pid)
    .bind(dataset)
    .execute(&mut *c)
    .await?;
    drop(c);
    let all = text(&e.archive(guardian).await?);
    assert!(all.contains("GENEOPEN") && all.contains("f_0000000000000001"));
    for trace in [
        "GENESECRET",
        "f_0000000000000002",
        "genome-facts.json\n",
        "genome facts",
    ] {
        assert!(!all.contains(trace), "the sensitive finding shows: {trace}");
    }
    let full = text(&e.archive(ExportReach::FULL).await?);
    assert!(full.contains("GENESECRET") && full.contains("genome facts"));
    Ok(())
}

/// read:sensitive opens a sensitive record only with the scope of its own category.
#[tokio::test]
async fn a_sensitive_result_needs_its_own_scope_in_an_export() -> R {
    let e = Env::new().await?;
    let mut c = e.db.pool.acquire().await?;
    for (category, name) in [
        ("laboratory", "Synthetic secret lab"),
        ("vital-signs", "Synthetic secret vital"),
    ] {
        let row = json!({
            "id": Uuid::new_v4(), "category": category, "source_kind": "clinical", "printed_name": name, "alias_group": name,
            "printed_value": "1", "derivation_version": "test", "effective_at": "2026-05-01T10:00:00Z", "status": "current", "accepted_by": "person",
            "recorded_at": "2026-05-02T10:00:00Z", "sensitivity": ["sexual_health"],
            "fhir": {"resourceType": "Observation", "code": {"text": name}},
        });
        e.row(&mut c, "observation", row).await?;
    }
    drop(c);
    let reads_vitals = e
        .guardian(&["read:summary", "read:labs", "read:vitals", "read:sensitive"])
        .await?;
    let all = text(&e.archive(reads_vitals).await?);
    assert!(all.contains("Synthetic secret lab") && all.contains("Synthetic secret vital"));
    let no_labs = e.guardian(&["read:summary", "read:vitals", "read:sensitive"]).await?;
    let all = text(&e.archive(no_labs).await?);
    assert!(all.contains("Synthetic secret vital"), "a readable result is gone");
    assert!(
        !all.contains("Synthetic secret lab"),
        "a sensitive result shows without its scope"
    );
    Ok(())
}

/// A stored daily state says how many facts it left out as sensitive.
#[tokio::test]
async fn a_daily_state_does_not_count_the_sensitive_facts_in_an_export_without_them() -> R {
    let e = Env::new().await?;
    let guardian = e.guardian(&PLAIN).await?;
    sqlx::query(
        "insert into state_snapshot (profile_id, as_of, rules_version, rules_sha256, derivation_version, state_hash, body) \
         select $1, day::timestamptz, 'test', decode('00', 'hex'), 'test', decode('00', 'hex'), body::jsonb \
         from (values ('2026-05-01', '{\"withheld\": {\"sensitive\": 2, \"minor_rule\": 0}}'), \
                      ('2026-05-02', '{\"withheld\": {\"sensitive\": 2, \"minor_rule\": 3}}'), \
                      ('2026-05-03', '{\"withheld\": null}')) as s(day, body)",
    )
    .bind(e.pid)
    .execute(&e.db.pool)
    .await?;
    let counts = async |reach| -> anyhow::Result<Vec<Value>> {
        let mut rows: Vec<Value> = e.archive(reach).await?["ownhealth/state_snapshot.ndjson"]
            .iter()
            .map(|line| serde_json::from_str(line))
            .collect::<Result<_, _>>()?;
        rows.sort_by_key(|row| row["as_of"].to_string());
        Ok(rows.iter().map(|row| row["body"]["withheld"].clone()).collect())
    };
    let mut c = e.db.pool.acquire().await?;
    write_audit(
        &mut c,
        &AuditEvent {
            profile_id: Some(e.pid),
            withheld: Some(json!({"sensitive": 4, "by_scope": ["read:labs", "sensitive"], "minor_rule": 0})),
            ..AuditEvent::new("user", "ui", "search")
        },
    )
    .await?;
    drop(c);
    let logged = async |reach| -> anyhow::Result<Vec<Value>> {
        let rows: Vec<Value> = e.archive(reach).await?["ownhealth/audit_event.ndjson"]
            .iter()
            .map(|line| serde_json::from_str(line))
            .collect::<Result<_, _>>()?;
        Ok(rows
            .iter()
            .filter(|row| row["action"] == "search")
            .map(|row| row["withheld"].clone())
            .collect())
    };
    assert_eq!(
        logged(guardian).await?,
        [json!({"sensitive": 0, "by_scope": ["read:labs"], "minor_rule": 0})]
    );
    assert_eq!(logged(ExportReach::FULL).await?[0]["sensitive"], 4);
    assert_eq!(
        counts(guardian).await?,
        [Value::Null, json!({"sensitive": 0, "minor_rule": 3}), Value::Null]
    );
    assert_eq!(
        counts(ExportReach::FULL).await?[0],
        json!({"sensitive": 2, "minor_rule": 0})
    );
    Ok(())
}

/// A made-up finding: (fact, gene, category, sensitive, adult_onset, carrier).
type Finding = (&'static str, &'static str, &'static str, bool, bool, bool);

/// One finding per flag.
const FINDINGS: [Finding; 4] = [
    ("f_00000000000000a1", "GENEOPEN", "pgx", false, false, false),
    ("f_00000000000000a2", "GENESENSITIVE", "acmg_sf", true, false, false),
    (
        "f_00000000000000a3",
        "GENEADULT",
        "monogenic_pathogenic",
        false,
        true,
        false,
    ),
    ("f_00000000000000a4", "GENECARRIER", "carrier", false, false, true),
];

/// One genome of `e.pid`: its file, the document it came in and, per finding, the ClinVar change, the
/// withdrawal, a note, a review item and an activity log line.
async fn genome(e: &Env) -> R {
    genome_with(e, &FINDINGS).await
}

async fn genome_with(e: &Env, findings: &[Finding]) -> R {
    let mut c = e.db.pool.acquire().await?;
    let sha = e
        .blobs
        .put_bytes(BlobOwner::Profile(e.pid), b"{\"synthetic\": \"whole genome\"}")?;
    let document: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type, status) \
         values ($1, $2, decode($3, 'hex'), 'Synthetic genome.json', 'application/json', 29, 'genomics', 'active') \
         returning id",
    )
    .bind(e.family.household_id)
    .bind(e.pid)
    .bind(&sha)
    .fetch_one(&mut *c)
    .await?;
    let src = e.src(&mut c, "minor-facts.json").await?;
    let dataset: Uuid = sqlx::query_scalar(
        "insert into genome_dataset (profile_id, sample_id, assay, facts_schema, facts_sha256, facts_blob, \
         owngenome_version, db_versions, src_id, document_id) values ($1, 'S1', 'wgs', 'ownhealth.genome-facts/v1', \
         decode($2, 'hex'), decode($2, 'hex'), '1.4.2', '{}', $3, $4) returning id",
    )
    .bind(e.pid)
    .bind(&sha)
    .bind(&src)
    .bind(document)
    .fetch_one(&mut *c)
    .await?;
    for (n, (fact, gene, category, sensitive, adult_onset, carrier)) in (1_i64..).zip(findings.iter().copied()) {
        let src = e.src(&mut c, &format!("minor-facts.json#{gene}")).await?;
        let finding: Uuid = sqlx::query_scalar(
            "insert into genome_finding (dataset_id, profile_id, fact_id, category, gene, evidence, confidence, \
             sensitive, adult_onset, carrier, src_id, fact) \
             values ($1, $2, $3, $4, $5, 'E1', 'high', $6, $7, $8, $9, '{}') returning id",
        )
        .bind(dataset)
        .bind(e.pid)
        .bind(fact)
        .bind(category)
        .bind(gene)
        .bind(sensitive)
        .bind(adult_onset)
        .bind(carrier)
        .bind(&src)
        .fetch_one(&mut *c)
        .await?;
        let event: Uuid = sqlx::query_scalar(
            "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
             carrier, old, new, release_to, alerted, fact_id) \
             values ($1, $2, $3, 'vus_resolved', $4, $5, $6, $7, '{}', '{}', '2026-10', true, $8) returning id",
        )
        .bind(e.pid)
        .bind(dataset)
        .bind(n)
        .bind(format!("{gene}-CHANGE"))
        .bind(sensitive)
        .bind(adult_onset)
        .bind(carrier)
        .bind(fact)
        .fetch_one(&mut *c)
        .await?;
        // a change that this version stored: it reads the same at every age
        sqlx::query("insert into genome_event_reader (event_id) values ($1)")
            .bind(event)
            .execute(&mut *c)
            .await?;
        sqlx::query("insert into genome_finding_withdrawal (profile_id, fact_id, reason) values ($1, $2, $3)")
            .bind(e.pid)
            .bind(fact)
            .bind(format!("{gene}-WITHDRAWN"))
            .execute(&mut *c)
            .await?;
        let note = json!({"kind": "journal", "author_kind": "person", "attach_to": src,
            "body": format!("{gene}-NOTE")});
        e.row(&mut c, "note", note).await?;
        e.review(&mut c, json!({"event_id": event, "text": format!("{gene}-REVIEW")}))
            .await?;
        e.audit(&mut c, "genome_finding", &[finding], &format!("{gene}-LOG"))
            .await?;
    }
    Ok(())
}

/// What each finding leaves in an archive.
const TRACES: [&str; 6] = ["", "-CHANGE", "-WITHDRAWN", "-NOTE", "-REVIEW", "-LOG"];

fn assert_genome(all: &str, genes: &[&str], file: bool, who: &str) {
    for (fact, gene, ..) in FINDINGS {
        let shown = genes.contains(&gene);
        // only a minor's archive shows one finding alone. Its log keeps every entry, without the ids and the arguments
        let minor = genes.len() == 1;
        assert_eq!(all.contains(fact), shown, "{who}: the fact id of {gene}");
        for trace in TRACES {
            assert_eq!(
                all.contains(&format!("\"{gene}{trace}\"")),
                shown && !(minor && trace == "-LOG"),
                "{who}: {gene}{trace}"
            );
        }
    }
    assert_eq!(all.contains("whole genome"), file, "{who}: the genome file");
    assert_eq!(
        all.contains("Synthetic genome.json"),
        file,
        "{who}: the genome document"
    );
}

/// Issue 547: the app withholds these findings of a minor from everyone, whatever the scopes.
#[tokio::test]
async fn an_export_of_a_minor_holds_no_finding_that_the_app_withholds_from_everyone() -> R {
    let mut e = Env::new().await?;
    e.pid = e.family.profile("lucia");
    genome(&e).await?;
    let mut sensitive = PLAIN.to_vec();
    sensitive.push("read:sensitive");
    for (who, reach) in [
        ("a guardian", e.guardian(&PLAIN).await?),
        ("a guardian with read:sensitive", e.guardian(&sensitive).await?),
        ("the whole reach", ExportReach::FULL),
    ] {
        assert_genome(&text(&e.archive(reach).await?), &["GENEOPEN"], false, who);
    }
    Ok(())
}

/// The rule ends on the birthday the household's age of majority names, and an unknown birth date is
/// no minor's, as in the app. An adult's archive follows the caller's grant alone.
#[tokio::test]
async fn an_export_opens_the_genome_on_the_day_of_majority() -> R {
    let mut e = Env::new().await?;
    e.pid = e.family.profile("lucia");
    genome(&e).await?;
    let all = ["GENEOPEN", "GENESENSITIVE", "GENEADULT", "GENECARRIER"];
    let plain = e.guardian(&PLAIN).await?;
    let born = async |when: &str| -> R {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "update profile set birth_date = {when} where id = $1"
        )))
        .bind(e.pid)
        .execute(&e.db.pool)
        .await?;
        Ok(())
    };
    let today = "(now() at time zone 'UTC')::date";
    born(&format!("({today} - interval '18 years' + interval '2 days')::date")).await?;
    assert_genome(
        &text(&e.archive(ExportReach::FULL).await?),
        &all[..1],
        false,
        "still 17",
    );
    for (who, when) in [
        ("18 today", format!("({today} - interval '18 years')::date")),
        ("no birth date", "null".to_string()),
    ] {
        born(&when).await?;
        assert_genome(&text(&e.archive(ExportReach::FULL).await?), &all, true, who);
        let kept = ["GENEOPEN", "GENEADULT", "GENECARRIER"];
        assert_genome(&text(&e.archive(plain).await?), &kept, false, who);
    }
    // the household's own age of majority decides
    born(&format!("({today} - interval '17 years')::date")).await?;
    sqlx::query("insert into household_setting (household_id, key, value) values ($1, 'age_of_majority', '16')")
        .bind(e.family.household_id)
        .execute(&e.db.pool)
        .await?;
    assert_genome(
        &text(&e.archive(ExportReach::FULL).await?),
        &all,
        true,
        "17, of age at 16",
    );
    Ok(())
}

/// A minor's archive says that the genome files stay out, whether or not there is one, and no entry of its log
/// counts what was left out (issue 561). An adult's log keeps the counts the caller may read.
#[tokio::test]
async fn an_export_of_a_minor_says_the_rule_and_counts_nothing_it_left_out() -> R {
    let mut e = Env::new().await?;
    let left_out = async |pid: Uuid| -> anyhow::Result<Value> {
        let mut c = e.db.pool.acquire().await?;
        let mut out = Cursor::new(Vec::new());
        let manifest = export_profile_for(&mut c, &e.blobs, pid, &mut out, "zip", ExportReach::FULL).await?;
        Ok(manifest["left_out"].clone())
    };
    let (lucia, carmen) = (e.family.profile("lucia"), e.family.profile("carmen"));
    let before = left_out(lucia).await?;
    assert!(
        before[0].as_str().is_some_and(|line| line.contains("genome file")),
        "a minor's archive names the rule: {before}"
    );
    assert_eq!(left_out(carmen).await?, Value::Null, "an adult's archive is as before");
    e.pid = lucia;
    genome(&e).await?;
    let mut c = e.db.pool.acquire().await?;
    let withheld = json!({"sensitive": 4, "by_scope": ["sensitive"], "minor_rule": 3});
    write_audit(
        &mut c,
        &AuditEvent {
            profile_id: Some(lucia),
            withheld: Some(withheld.clone()),
            ..AuditEvent::new("user", "ui", "search")
        },
    )
    .await?;
    let manifest = {
        let mut out = Cursor::new(Vec::new());
        export_profile_for(&mut c, &e.blobs, lucia, &mut out, "zip", ExportReach::FULL).await?
    };
    drop(c);
    assert_eq!(manifest["left_out"], before, "the line does not depend on the genome");
    let logged = async |reach: ExportReach| -> anyhow::Result<Value> {
        let archive = e.archive(reach).await?;
        let rows: Vec<Value> = archive["ownhealth/audit_event.ndjson"]
            .iter()
            .map(|line| serde_json::from_str(line))
            .collect::<Result<_, _>>()?;
        let row = rows.into_iter().find(|row| row["action"] == "search");
        Ok(row.map_or(Value::Null, |row| row["withheld"].clone()))
    };
    assert_eq!(logged(ExportReach::FULL).await?, json!({"by_scope": ["sensitive"]}));
    assert_eq!(logged(e.guardian(&PLAIN).await?).await?, json!({"by_scope": []}));
    Ok(())
}

/// Issue 554: with the app's switch off, the genome page and the file route show nobody an adult's
/// sensitive findings or genome files, the owner included, and neither does an archive.
#[tokio::test]
async fn an_export_of_an_adult_follows_the_genome_switch_of_the_app_for_every_caller() -> R {
    let all = ["GENEOPEN", "GENESENSITIVE", "GENEADULT", "GENECARRIER"];
    let shown = ["GENEOPEN", "GENEADULT", "GENECARRIER"];
    let scopes = all_scopes();
    let every: Vec<&str> = scopes.iter().map(|scope| &**scope).collect();
    for (who, slug) in [("the owner", "alex"), ("a guardian of an adult", "carmen")] {
        let mut e = Env::new().await?;
        e.pid = e.family.profile(slug);
        genome(&e).await?;
        if slug == "carmen" {
            e.guardian(&every).await?;
        }
        // the agents' switch is another consent: it opens nothing here
        for agents in [false, true] {
            e.genome_switches(false, agents).await?;
            let reach = e.reach().await?;
            assert_genome(&text(&e.archive(reach).await?), &shown, false, who);
            let line = e.left_out(reach).await?;
            assert!(
                line[0].as_str().is_some_and(|line| line.contains("switch")),
                "{who}: the manifest names the switch: {line}"
            );
        }
        e.genome_switches(true, false).await?;
        let reach = e.reach().await?;
        assert_genome(&text(&e.archive(reach).await?), &all, true, who);
        assert_eq!(e.left_out(reach).await?, Value::Null, "{who}: nothing is left out");
    }
    Ok(())
}

/// The file route opens a genome file with read:genome_raw only, and so does the archive.
#[tokio::test]
async fn an_export_holds_a_genome_file_only_for_a_grant_that_opens_it_in_the_app() -> R {
    let e = Env::new().await?;
    genome(&e).await?;
    e.genome_switches(true, true).await?;
    let sensitive = e.guardian(&[&PLAIN[..], &["read:sensitive"]].concat()).await?;
    let all = ["GENEOPEN", "GENESENSITIVE", "GENEADULT", "GENECARRIER"];
    assert_genome(
        &text(&e.archive(sensitive).await?),
        &all,
        false,
        "without read:genome_raw",
    );
    let raw = e
        .guardian(&[&PLAIN[..], &["read:sensitive", "read:genome_raw"]].concat())
        .await?;
    assert_genome(&text(&e.archive(raw).await?), &all, true, "with read:genome_raw");
    Ok(())
}

/// The line about the switch comes from the switch and the genome data, never from a finding. Without
/// genome data the archive is as before, with the switch in its first state, which is off.
#[tokio::test]
async fn an_export_says_the_genome_switch_is_off_without_saying_what_the_genome_holds() -> R {
    let logged = async |e: &Env, reach: ExportReach| -> anyhow::Result<Value> {
        let archive = e.archive(reach).await?;
        let rows: Vec<Value> = archive["ownhealth/audit_event.ndjson"]
            .iter()
            .map(|line| serde_json::from_str(line))
            .collect::<Result<_, _>>()?;
        let row = rows.into_iter().find(|row| row["action"] == "search");
        Ok(row.map_or(Value::Null, |row| row["withheld"].clone()))
    };
    let withheld = json!({"sensitive": 2, "by_scope": ["sensitive"]});
    let mut lines = Vec::new();
    for findings in [&FINDINGS[..1], &FINDINGS[..]] {
        let mut e = Env::new().await?;
        e.pid = e.family.profile("alex");
        let mut c = e.db.pool.acquire().await?;
        write_audit(
            &mut c,
            &AuditEvent {
                profile_id: Some(e.pid),
                withheld: Some(withheld.clone()),
                ..AuditEvent::new("user", "ui", "search")
            },
        )
        .await?;
        drop(c);
        let owner = e.reach().await?;
        assert_eq!(e.left_out(owner).await?, Value::Null, "no genome data, no line");
        assert_eq!(
            logged(&e, owner).await?,
            withheld,
            "no genome data, the counts are as before"
        );
        genome_with(&e, findings).await?;
        assert_eq!(
            logged(&e, owner).await?,
            json!({"sensitive": 0, "by_scope": []}),
            "a count would tell that there is a sensitive result"
        );
        lines.push(e.left_out(owner).await?);
    }
    assert!(lines[0][0].is_string(), "the line is there without a sensitive finding");
    assert_eq!(lines[0], lines[1], "the line is the same with one");

    // a genome file nothing was read from: only a grant that could open it is told
    let e = Env::new().await?;
    let mut c = e.db.pool.acquire().await?;
    write_audit(
        &mut c,
        &AuditEvent {
            profile_id: Some(e.pid),
            withheld: Some(withheld.clone()),
            ..AuditEvent::new("user", "ui", "search")
        },
    )
    .await?;
    drop(c);
    let not_raw: Vec<String> = all_scopes()
        .into_iter()
        .filter(|scope| scope != "read:genome_raw")
        .collect();
    let not_raw: Vec<&str> = not_raw.iter().map(String::as_str).collect();
    let no_file = e.guardian(&not_raw).await?;
    let before = e.archive(no_file).await?;
    assert_eq!(logged(&e, no_file).await?, withheld, "the counts before the file");
    let sha = e
        .blobs
        .put_bytes(BlobOwner::Profile(e.pid), b"{\"synthetic\": \"unread genome\"}")?;
    sqlx::query(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type, status) \
         values ($1, $2, decode($3, 'hex'), 'Synthetic unread.json', 'application/json', 30, 'genomics', 'active')",
    )
    .bind(e.family.household_id)
    .bind(e.pid)
    .bind(&sha)
    .execute(&e.db.pool)
    .await?;
    let plain = e.guardian(&PLAIN).await?;
    assert_eq!(e.left_out(plain).await?, Value::Null, "a plain grant is not told");
    assert_eq!(
        e.left_out(no_file).await?,
        Value::Null,
        "a grant without read:genome_raw is not told"
    );
    let after = e.archive(no_file).await?;
    assert!(
        before == after,
        "the archive tells the unread file: {:?}",
        difference(&before, &after)
    );
    let reads = e
        .guardian(&[&PLAIN[..], &["read:sensitive", "read:genome_raw"]].concat())
        .await?;
    assert_eq!(e.left_out(reads).await?, lines[0], "a grant that could open it");
    assert!(
        !text(&e.archive(reads).await?).contains("unread"),
        "the file stays out with the switch off"
    );
    e.genome_switches(true, false).await?;
    let reads = e.reach().await?;
    assert!(
        text(&e.archive(reads).await?).contains("unread genome"),
        "the switch opens it"
    );
    Ok(())
}

/// A stored result of the profile with these privacy labels.
async fn result(e: &Env, c: &mut PgConnection, name: &str, value: &str, labels: &[&str]) -> anyhow::Result<Uuid> {
    let row = json!({
        "id": Uuid::new_v4(), "category": "laboratory", "source_kind": "clinical", "printed_name": name, "alias_group": name,
        "printed_value": value, "derivation_version": "test", "effective_at": "2026-05-01T10:00:00Z", "status": "current",
        "accepted_by": "person", "recorded_at": "2026-05-02T10:00:00Z", "sensitivity": labels,
        "fhir": {"resourceType": "Observation", "code": {"text": name}},
    });
    e.row(c, "observation", row).await
}

/// One review item of the profile with these columns.
async fn held(e: &Env, c: &mut PgConnection, kind: &str, reasons: &[&str], payload: Value) -> anyhow::Result<Uuid> {
    Ok(sqlx::query_scalar(
        "insert into review_item (household_id, profile_id, kind, reasons, payload, created_at)
         values ($1, $2, $3, $4, $5, '2026-05-03T10:00:00Z') returning id",
    )
    .bind(e.family.household_id)
    .bind(e.pid)
    .bind(kind)
    .bind(reasons)
    .bind(payload)
    .fetch_one(c)
    .await?)
}

/// Issue 559: a held row says which stored results it repeats or contradicts, with their values. The archive of a
/// caller who may not read one holds the row as it would be with no such result on file.
#[tokio::test]
async fn a_held_row_tells_an_export_nothing_of_a_result_the_caller_may_not_read() -> R {
    let e = Env::new().await?;
    let guardian = e.guardian(&PLAIN).await?;
    let mut c = e.db.pool.acquire().await?;
    let plain = result(&e, &mut c, "synthetic-a", "87.65", &[]).await?;
    let fine = json!({"name": "grounded", "ok": true});
    let conflict = |value: &str, id: Option<Uuid>| {
        let named = id.map(|id| format!(" ({id})")).unwrap_or_default();
        json!({"name": "conflict", "ok": false, "reason": "conflict",
               "detail": format!("another document holds {value} for this date{named}")})
    };
    let observation = |group: &str| {
        json!({"category": "laboratory", "alias_group": group, "printed_name": group, "printed_value": "1",
               "effective_at": "2026-05-01T10:00:00Z"})
    };
    let readable = conflict("87.65", Some(plain));
    let secret = Uuid::new_v4();
    let hidden = conflict("123.45", Some(secret));
    let unnamed = conflict("123.45", None);
    let range = json!({"name": "range", "ok": false, "reason": "range_parse", "detail": "judged in 123.45"});
    // (kind, the row with no sensitive result on file, the same row with one)
    let rows = [
        (
            "candidate_row",
            (
                vec![],
                json!({"observation": observation("synthetic-a"), "checks": [fine], "why_not": []}),
            ),
            (
                vec!["conflict"],
                json!({"observation": observation("synthetic-a"), "checks": [fine, hidden], "stored_matches": [hidden],
                       "why_not": ["a check failed"]}),
            ),
        ),
        // the readable match stays, in the place of the hidden one
        (
            "candidate_row",
            (
                vec!["conflict"],
                json!({"observation": observation("synthetic-a"), "checks": [fine, readable], "why_not": ["a check failed"]}),
            ),
            (
                vec!["conflict"],
                json!({"observation": observation("synthetic-a"), "checks": [fine, hidden],
                       "stored_matches": [hidden, readable], "why_not": ["a check failed"]}),
            ),
        ),
        // a check of an older import names no result
        (
            "candidate_row",
            (
                vec![],
                json!({"observation": observation("synthetic-b"), "checks": [fine], "why_not": []}),
            ),
            (
                vec!["conflict"],
                json!({"observation": observation("synthetic-b"), "checks": [fine, unnamed], "why_not": ["a check failed"]}),
            ),
        ),
        // each row an agent proposes has its own checks
        (
            "agent_proposal",
            (
                vec!["conflict"],
                json!({"rows": [{"observation": observation("synthetic-a"), "checks": [fine]},
                                {"observation": observation("synthetic-a"), "checks": [fine, readable]}]}),
            ),
            (
                vec!["conflict"],
                json!({"rows": [{"observation": observation("synthetic-a"), "checks": [fine], "hidden_checks": [hidden]},
                                {"observation": observation("synthetic-a"), "checks": [fine, readable],
                                 "hidden_checks": [hidden, readable]}]}),
            ),
        ),
        // the two lists of checks an item queued before issue 517 holds, and those of a proposed change
        (
            "candidate_row",
            (
                vec![],
                json!({"observation": observation("synthetic-a"), "checks": [fine]}),
            ),
            (
                vec![],
                json!({"observation": observation("synthetic-a"), "checks": [range], "routing_checks": [fine]}),
            ),
        ),
        (
            "mcp_change",
            (
                vec![],
                json!({"category": "read:labs", "draft": {"fields": {}}, "checks": [fine]}),
            ),
            (
                vec![],
                json!({"category": "read:labs", "draft": {"fields": {}}, "checks": [range], "unassessed_checks": [fine]}),
            ),
        ),
    ];
    let mut later = Vec::new();
    for (kind, (reasons, payload), after) in rows {
        later.push((held(&e, &mut c, kind, &reasons, payload).await?, after));
    }
    let before = e.archive(guardian).await?;
    assert_eq!(before["ownhealth/review_item.ndjson"].len(), later.len());
    assert!(text(&before).contains("holds 87.65"), "a readable match is gone");

    for (id, (reasons, payload)) in later {
        sqlx::query("update review_item set reasons = $2, payload = $3 where id = $1")
            .bind(id)
            .bind(reasons)
            .bind(payload)
            .execute(&mut *c)
            .await?;
    }
    result(&e, &mut c, "synthetic-b", "123.45", &["sexual_health"]).await?;
    let id = result(&e, &mut c, "synthetic-a", "123.45", &["sexual_health"]).await?;
    sqlx::query("update review_item set payload = replace(payload::text, $1, $2)::jsonb where profile_id = $3")
        .bind(secret.to_string())
        .bind(id.to_string())
        .bind(e.pid)
        .execute(&mut *c)
        .await?;
    drop(c);
    let after = e.archive(guardian).await?;
    assert_eq!(
        difference(&before, &after),
        Vec::<String>::new(),
        "the sensitive result shows"
    );

    // who may read it is told, as on the review card, and nobody gets the fields the card reads
    let reads = e.guardian(&[&PLAIN[..], &["read:sensitive"]].concat()).await?;
    for reach in [reads, ExportReach::FULL] {
        let items = e.archive(reach).await?["ownhealth/review_item.ndjson"].join("\n");
        assert_eq!(items.lines().count(), 6, "{items}");
        assert!(items.matches("holds 123.45").count() >= 3, "{items}");
        for field in ["stored_matches", "hidden_checks", "routing_checks", "unassessed_checks"] {
            assert!(!items.contains(field), "{field}: {items}");
        }
    }
    Ok(())
}

/// Issue 559: a re-derivation lists the results it rewrote and those it held. A caller who may not read one is given
/// the list without it, and no item when none is left.
#[tokio::test]
async fn a_rederivation_lists_only_the_results_the_caller_may_read_in_an_export() -> R {
    let e = Env::new().await?;
    let guardian = e.guardian(&PLAIN).await?;
    let mut c = e.db.pool.acquire().await?;
    let plain = result(&e, &mut c, "synthetic-a", "87.65", &[]).await?;
    let entry = |id: Uuid, value: &str| json!({"old": id, "new": id, "changed": {"value_canonical": ["1", value]}});
    let mixed = held(
        &e,
        &mut c,
        "rederive_diff",
        &[],
        json!({"derivation_version": "test", "rows": [entry(plain, "87.65")]}),
    )
    .await?;
    let before = e.archive(guardian).await?;
    assert_eq!(
        before["ownhealth/review_item.ndjson"].len(),
        1,
        "a readable re-derivation is gone"
    );
    assert!(before["ownhealth/review_item.ndjson"][0].contains("87.65"));

    let secret = result(&e, &mut c, "synthetic-b", "123.45", &["sexual_health"]).await?;
    let only = json!({"derivation_version": "test", "rows": [entry(secret, "123.45")], "held": [{"old": secret}]});
    held(&e, &mut c, "rederive_diff", &[], only.clone()).await?;
    sqlx::query("update review_item set payload = $2 where id = $1")
        .bind(mixed)
        .bind(
            json!({"derivation_version": "test", "rows": [entry(secret, "123.45"), entry(plain, "87.65")],
                     "held": [{"old": secret}]}),
        )
        .execute(&mut *c)
        .await?;
    drop(c);
    let after = e.archive(guardian).await?;
    assert_eq!(
        difference(&before, &after),
        Vec::<String>::new(),
        "the sensitive result shows"
    );
    let full = e.archive(ExportReach::FULL).await?;
    assert_eq!(full["ownhealth/review_item.ndjson"].len(), 2);
    assert_eq!(
        full["ownhealth/review_item.ndjson"]
            .join("\n")
            .matches("123.45")
            .count(),
        2
    );
    Ok(())
}

/// Issue 559: a held result a range for pregnancy could judge is exported unassessed, as a stored one is, so the
/// archive of a caller without read:sensitive tells no pregnancy apart.
#[tokio::test]
async fn a_held_result_a_pregnancy_could_change_is_exported_unassessed() -> R {
    let e = Env::new().await?;
    let guardian = e.guardian(&PLAIN).await?;
    let mut c = e.db.pool.acquire().await?;
    let judged = json!({
        "observation": {"category": "laboratory", "alias_group": "synthetic-a", "printed_name": "Synthetic",
                        "printed_value": "11,5", "effective_at": "2026-05-12T07:00:00Z", "interpretation": "L",
                        "printed_ref_range": "Mujeres: 12,0-16,0; 3er trimestre: 11,0-14,0"},
        "checks": [{"name": "range", "ok": true}],
    });
    held(&e, &mut c, "candidate_row", &[], judged).await?;
    drop(c);
    let item = async |reach: ExportReach| -> anyhow::Result<Value> {
        let lines = e.archive(reach).await?["ownhealth/review_item.ndjson"].clone();
        assert_eq!(lines.len(), 1, "{lines:?}");
        Ok(serde_json::from_str(&lines[0])?)
    };
    let shown = item(guardian).await?;
    assert_eq!(
        shown["payload"]["observation"]["interpretation"],
        Value::Null,
        "{shown}"
    );
    assert_eq!(shown["payload"]["checks"], json!([]), "{shown}");
    let full = item(ExportReach::FULL).await?;
    assert_eq!(full["payload"]["observation"]["interpretation"], "L", "{full}");
    Ok(())
}

/// Issue 559: a file that looks like a closed one tells of it, and so does a conflict about a sensitive relative.
/// The fields of a relative's item that the review card shows nobody are in no archive.
#[tokio::test]
async fn an_item_about_a_closed_file_or_relative_stays_out_of_an_export() -> R {
    let e = Env::new().await?;
    let guardian = e.guardian(&PLAIN).await?;
    let mut c = e.db.pool.acquire().await?;
    let open = e.device_file(&mut c, "open.txt").await?;
    let before = e.archive(guardian).await?;
    let closed = e.device_file(&mut c, "closed.txt").await?;
    sqlx::query("update document set flags = coalesce(flags, '{}') || '{\"sensitive\": 1}' where id = $1")
        .bind(closed)
        .execute(&mut *c)
        .await?;
    let copy = held(
        &e,
        &mut c,
        "near_duplicate",
        &["near_duplicate"],
        json!({"document_id": open, "same_as": closed, "pages": 1}),
    )
    .await?;
    sqlx::query("update review_item set document_id = $2, ref_table = 'document', ref_id = $3 where id = $1")
        .bind(copy)
        .bind(open)
        .bind(closed)
        .execute(&mut *c)
        .await?;
    held(
        &e,
        &mut c,
        "family_conflict",
        &[],
        json!({"ancestor_id": Uuid::new_v4(), "fields": ["Synthetic secret condition"], "digest_seen": "synthetic"}),
    )
    .await?;
    held(
        &e,
        &mut c,
        "mcp_change",
        &[],
        json!({"category": "read:records", "draft": {"fields": {}}, "record_source_access": {"sources": []}}),
    )
    .await?;
    let adopt = json!({"member_id": Uuid::new_v4(), "suggested_ancestor_id": Uuid::new_v4()});
    held(
        &e,
        &mut c,
        "family_adopt",
        &["a shared relative looks like the same person"],
        adopt,
    )
    .await?;
    // the earlier result is an ordinary one, in a file with a sensitive one
    let amended = json!({"old_printed_value": "1", "old_document_id": closed});
    held(&e, &mut c, "amended_report", &["amended_value"], amended).await?;
    e.audit(&mut c, "review_item", &[copy], "action=dismiss").await?;
    drop(c);
    let after = e.archive(guardian).await?;
    let items = &after["ownhealth/review_item.ndjson"];
    let mut items: Vec<Value> = items
        .iter()
        .map(|line| serde_json::from_str(line))
        .collect::<Result<_, _>>()?;
    items.sort_by_key(|item| item["kind"].to_string());
    let kinds: Vec<&Value> = items.iter().map(|item| &item["kind"]).collect();
    assert_eq!(kinds, ["amended_report", "mcp_change"], "{items:?}");
    let unlinked = json!({"old_printed_value": "1", "old_document_id": null});
    assert_eq!(items[0]["payload"], unlinked, "the link reads as no link");
    assert_eq!(items[1]["payload"].get("record_source_access"), None, "{items:?}");
    for (name, lines) in &before {
        if name != "ownhealth/review_item.ndjson" && name != "manifest" {
            assert_eq!(&after[name], lines, "{name}");
        }
    }
    let full = e.archive(ExportReach::FULL).await?["ownhealth/review_item.ndjson"].join("\n");
    assert_eq!(full.lines().count(), 5, "{full}");
    assert!(full.contains(&closed.to_string()), "{full}");
    for field in [
        "ancestor_id",
        "Synthetic secret condition",
        "digest_seen",
        "record_source_access",
    ] {
        assert!(!full.contains(field), "{field}: {full}");
    }
    Ok(())
}

/// Issue 615: a document that looks like an earlier one names it, and so does the item that says so. Once the earlier
/// document is on another profile, no archive of the old profile names it in either place, whoever asks. The later
/// document stays and reads as one that looks like no other.
#[tokio::test]
async fn i615_an_export_names_no_earlier_document_that_moved_to_another_profile() -> R {
    let e = Env::new().await?;
    let guardian = e.guardian(&[&PLAIN[..], &["read:wearables"]].concat()).await?;
    let mut c = e.db.pool.acquire().await?;
    let earlier = e.device_file(&mut c, "earlier.txt").await?;
    let later = e.device_file(&mut c, "later.txt").await?;
    let near = NearDuplicate {
        document_id: earlier,
        pages: 1,
        max_phash_distance: Some(0),
        max_simhash_distance: None,
    };
    let open = flag_near_duplicate(&mut c, later, &near).await?;
    // a decided item says the same
    let closed = held(
        &e,
        &mut c,
        "near_duplicate",
        &["near_duplicate"],
        json!({"document_id": later, "same_as": earlier, "pages": 1}),
    )
    .await?;
    sqlx::query(
        "update review_item set document_id = $2, ref_table = 'document', ref_id = $3, status = 'dismissed' where id = $1",
    )
    .bind(closed)
    .bind(later)
    .bind(earlier)
    .execute(&mut *c)
    .await?;
    let rows = |archive: &Archive, table: &str| -> anyhow::Result<Vec<Value>> {
        let lines = archive.get(&format!("ownhealth/{table}.ndjson")).cloned();
        Ok(lines
            .unwrap_or_default()
            .iter()
            .map(|line| serde_json::from_str(line))
            .collect::<Result<_, _>>()?)
    };
    for (who, reach) in [("the owner", ExportReach::FULL), ("a guardian", guardian)] {
        let archive = e.archive(reach).await?;
        let named: Vec<Value> = rows(&archive, "document")?
            .into_iter()
            .filter(|row| row["id"] == json!(later))
            .map(|row| row["near_duplicate_of"].clone())
            .collect();
        assert_eq!(named, [json!(earlier)], "{who}: both documents are on the profile");
        let items = text(&archive);
        for id in [open, closed] {
            assert!(items.contains(&id.to_string()), "{who}: {items}");
        }
    }
    // a withdrawn file is still on the profile, and the app shows the item too
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(earlier)
        .execute(&mut *c)
        .await?;
    let withdrawn = e.archive(ExportReach::FULL).await?;
    assert!(
        text(&withdrawn).contains(&open.to_string()),
        "the earlier document is only withdrawn"
    );

    sqlx::query("update document set status = 'active', profile_id = $2 where id = $1")
        .bind(earlier)
        .bind(e.family.profile("lucia"))
        .execute(&mut *c)
        .await?;
    for (who, reach) in [("the owner", ExportReach::FULL), ("a guardian", guardian)] {
        let archive = e.archive(reach).await?;
        let items = rows(&archive, "review_item")?;
        assert!(
            !items.iter().any(|item| item["kind"] == "near_duplicate"),
            "{who}: an item tells of the document that moved: {items:?}"
        );
        let documents = rows(&archive, "document")?;
        let named: Vec<&Value> = documents
            .iter()
            .filter(|row| row["id"] == json!(later))
            .map(|row| &row["near_duplicate_of"])
            .collect();
        assert_eq!(named, [&Value::Null], "{who}: the later document names it");
        let all = text(&archive);
        assert!(!all.contains(&earlier.to_string()), "{who}: another place names it");
    }
    let stored: Option<Uuid> = sqlx::query_scalar("select near_duplicate_of from document where id = $1")
        .bind(later)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(stored, Some(earlier), "what is stored does not change");
    Ok(())
}

/// Issue 559: an item about a shared relative that is not sensitive stays, without the fields only the preview lists.
#[tokio::test]
async fn an_item_about_an_ordinary_shared_relative_stays_in_an_export() -> R {
    let e = Env::new().await?;
    let guardian = e.guardian(&PLAIN).await?;
    let mut c = e.db.pool.acquire().await?;
    let ancestor: Uuid = sqlx::query_scalar("insert into family_ancestor (household_id) values ($1) returning id")
        .bind(e.family.household_id)
        .fetch_one(&mut *c)
        .await?;
    let conflict = json!({"ancestor_id": ancestor, "fields": [], "digest_seen": "synthetic"});
    held(&e, &mut c, "family_conflict", &[], conflict).await?;
    let adopt = json!({"suggested_ancestor_id": ancestor});
    held(&e, &mut c, "family_adopt", &[], adopt).await?;
    drop(c);
    let items = e.archive(guardian).await?["ownhealth/review_item.ndjson"].join("\n");
    assert_eq!(items.lines().count(), 2, "{items}");
    assert!(!items.contains(&ancestor.to_string()), "{items}");
    Ok(())
}

/// Issue 561: a daily state of a minor from an older version holds the number of hidden results, and its hash
/// covers that number. Every state of a minor reads the same, and an adult's keeps what it says.
#[tokio::test]
async fn a_daily_state_of_a_minor_tells_an_export_nothing_of_a_hidden_result() -> R {
    let mut e = Env::new().await?;
    for (slug, minor) in [("lucia", true), ("alex", false)] {
        e.pid = e.family.profile(slug);
        sqlx::query(
            "insert into state_snapshot (profile_id, as_of, rules_version, rules_sha256, derivation_version, state_hash, \
             body) select $1, day::timestamptz, 'test', decode('00', 'hex'), 'test', decode(hash, 'hex'), body::jsonb \
             from (values ('2026-05-01', '01', '{\"state_hash\": \"01\", \"withheld\": {\"sensitive\": 2, \"minor_rule\": 3}}'), \
                          ('2026-05-02', '02', '{\"state_hash\": \"02\", \"withheld\": null}')) as s(day, hash, body)",
        )
        .bind(e.pid)
        .execute(&e.db.pool)
        .await?;
        let mut states: Vec<Value> = e.archive(ExportReach::FULL).await?["ownhealth/state_snapshot.ndjson"]
            .iter()
            .map(|line| serde_json::from_str(line))
            .collect::<Result<_, _>>()?;
        states.sort_by_key(|row| row["as_of"].to_string());
        let told: Vec<Value> = states
            .iter()
            .map(|row| json!([row["state_hash"], row["body"]["state_hash"], row["body"]["withheld"]]))
            .collect();
        let same = json!([null, null, {"sensitive": 0, "minor_rule": 1}]);
        let expected = if minor {
            vec![same.clone(), same]
        } else {
            vec![
                json!(["\\x01", "01", {"sensitive": 2, "minor_rule": 3}]),
                json!(["\\x02", "02", null]),
            ]
        };
        assert_eq!(told, expected, "{slug}");
    }
    Ok(())
}

/// Issue 561: the log of a minor loses the ids of every entry that can hold genome results. An entry about another
/// sensitive record still stays out for a caller who may not read that record, and an entry about a hidden finding
/// stays in, without its ids.
#[tokio::test]
async fn an_entry_about_another_sensitive_record_of_a_minor_stays_out_of_an_export() -> R {
    let mut e = Env::new().await?;
    e.pid = e.family.profile("lucia");
    genome(&e).await?;
    let guardian = e.guardian(&PLAIN).await?;
    let mut c = e.db.pool.acquire().await?;
    let (secret_src, plain_src) = (e.src(&mut c, "secret").await?, e.src(&mut c, "plain").await?);
    let mut records = Vec::new();
    for (src, labels) in [(&secret_src, json!(["mental_health"])), (&plain_src, json!([]))] {
        let fields = json!({"text": "Synthetic condition", "sensitivity": labels, "src_id": src, "fhir": {}});
        records.push(e.row(&mut c, "condition", fields).await?.to_string());
    }
    let hidden: (Uuid, String) =
        sqlx::query_as("select id, src_id from genome_finding where profile_id = $1 and gene = 'GENECARRIER'")
            .bind(e.pid)
            .fetch_one(&mut *c)
            .await?;
    let finding = hidden.0.to_string();
    for (tool, resource, ids, srcs) in [
        ("GET /api/sources", Some("src"), vec![], vec![&secret_src]),
        ("get_source", None, vec![], vec![&secret_src]),
        ("get_health_status", None, vec![&records[0]], vec![]),
        // it names a hidden finding too
        ("get_health_status", None, vec![&records[0], &finding], vec![&hidden.1]),
        ("GET /api/sources", Some("src"), vec![], vec![&plain_src]),
        ("get_source", None, vec![], vec![&hidden.1]),
        ("get_health_status", None, vec![&records[1], &finding], vec![&hidden.1]),
    ] {
        write_audit(
            &mut c,
            &AuditEvent {
                profile_id: Some(e.pid),
                tool: Some(tool.into()),
                resource_type: resource.map(str::to_string),
                resource_ids: Some(ids.into_iter().cloned().collect()),
                src_ids: Some(srcs.into_iter().cloned().collect()),
                ..AuditEvent::new("user", "ui", "opened")
            },
        )
        .await?;
    }
    drop(c);
    let logged = async |reach: ExportReach| -> anyhow::Result<Vec<String>> {
        let mut tools = Vec::new();
        for line in &e.archive(reach).await?["ownhealth/audit_event.ndjson"] {
            let row: Value = serde_json::from_str(line)?;
            if row["action"] == "opened" {
                assert_eq!(json!([row["resource_ids"], row["src_ids"]]), json!([[], []]), "{row}");
                tools.push(row["tool"].as_str().unwrap_or_default().to_string());
            }
        }
        tools.sort();
        Ok(tools)
    };
    let open = ["GET /api/sources", "get_health_status", "get_source"];
    assert_eq!(logged(guardian).await?, open);
    assert_eq!(
        logged(ExportReach::FULL).await?.len(),
        7,
        "who reads the record reads the log about it"
    );
    Ok(())
}

/// Issue 614: a device file that only cites a sensitive result of another file follows it. It stays out for a
/// caller without the wearables scope, by the document of the link or of its source, and one that cites an
/// ordinary result stays in.
#[tokio::test]
async fn i614_a_device_file_linked_to_a_sensitive_result_needs_its_own_scope() -> R {
    let e = Env::new().await?;
    let mut c = e.db.pool.acquire().await?;
    let original = e.device_file(&mut c, "original.txt").await?;
    for (name, labels, by_link, by_source) in [
        ("cites-ordinary.txt", &[][..], true, true),
        ("link-cites-sensitive.txt", &["sexual_health"][..], true, false),
        ("source-cites-sensitive.txt", &["sexual_health"][..], false, true),
    ] {
        let copy = e.device_file(&mut c, name).await?;
        let row = json!({
            "id": Uuid::new_v4(), "category": "activity", "source_kind": "device", "printed_name": name,
            "alias_group": name, "printed_value": "1", "derivation_version": "test", "document_id": original,
            "effective_at": "2026-05-01T10:00:00Z", "accepted_by": "person", "sensitivity": labels,
            "status": "current", "recorded_at": "2026-05-02T10:00:00Z",
            "fhir": {"resourceType": "Observation", "code": {"text": name}},
        });
        let id = e.row(&mut c, "observation", row).await?;
        let src = if by_source {
            e.src_of(&mut c, copy).await?
        } else {
            e.src(&mut c, &format!("no-file/{name}")).await?
        };
        sqlx::query("insert into observation_link (observation_id, src_id, document_id) values ($1, $2, $3)")
            .bind(id)
            .bind(src)
            .bind(by_link.then_some(copy))
            .execute(&mut *c)
            .await?;
    }
    drop(c);
    let bytes = |name: &str| format!("Synthetic device bytes {name}.");
    let no_wearables = e.guardian(&["read:summary", "read:records", "read:sensitive"]).await?;
    let all = text(&e.archive(no_wearables).await?);
    assert!(
        all.contains(&bytes("cites-ordinary.txt")),
        "an ordinary result closes nothing"
    );
    for closed in ["original.txt", "link-cites-sensitive.txt", "source-cites-sensitive.txt"] {
        assert!(!all.contains(&bytes(closed)), "{closed} is in the export");
    }
    let reads = e
        .guardian(&["read:summary", "read:records", "read:wearables", "read:sensitive"])
        .await?;
    let all = text(&e.archive(reads).await?);
    for name in [
        "original.txt",
        "cites-ordinary.txt",
        "link-cites-sensitive.txt",
        "source-cites-sensitive.txt",
    ] {
        assert!(all.contains(&bytes(name)), "{name} is missing for who may read it");
    }
    Ok(())
}

/// Issue 619: a device file whose result has a sensitive later version from another source needs the wearables scope,
/// like one that holds the sensitive result itself. A later version without a label changes nothing.
#[tokio::test]
async fn i619_a_device_file_follows_the_later_version_of_its_result() -> R {
    let e = Env::new().await?;
    let mut c = e.db.pool.acquire().await?;
    for (name, labels) in [
        ("later-ordinary.txt", &[][..]),
        ("later-sensitive.txt", &["sexual_health"][..]),
    ] {
        let file = e.device_file(&mut c, name).await?;
        let row = |labels: &[&str]| {
            json!({
                "id": Uuid::new_v4(), "category": "activity", "source_kind": "device", "printed_name": name,
                "alias_group": name, "printed_value": "1", "derivation_version": "test",
                "effective_at": "2026-05-01T10:00:00Z", "accepted_by": "person", "sensitivity": labels,
                "status": "current", "recorded_at": "2026-05-02T10:00:00Z",
                "fhir": {"resourceType": "Observation", "code": {"text": name}},
            })
        };
        let mut first = row(&[]);
        first["document_id"] = json!(file);
        first["status"] = json!("superseded");
        let first = e.row(&mut c, "observation", first).await?;
        let mut later = row(labels);
        later["supersedes"] = json!(first);
        e.row(&mut c, "observation", later).await?;
    }
    drop(c);
    let bytes = |name: &str| format!("Synthetic device bytes {name}.");
    let no_wearables = e.guardian(&["read:summary", "read:records", "read:sensitive"]).await?;
    let all = text(&e.archive(no_wearables).await?);
    assert!(
        all.contains(&bytes("later-ordinary.txt")),
        "an ordinary version closes nothing"
    );
    assert!(
        !all.contains(&bytes("later-sensitive.txt")),
        "the file is in the export"
    );
    let reads = e
        .guardian(&["read:summary", "read:records", "read:wearables", "read:sensitive"])
        .await?;
    let all = text(&e.archive(reads).await?);
    assert!(
        all.contains(&bytes("later-sensitive.txt")),
        "missing for who may read it"
    );
    Ok(())
}

/// The same for a journal note read from a device file: a later version with a label needs read:summary.
#[tokio::test]
async fn i619_a_device_file_follows_the_later_version_of_its_note() -> R {
    let e = Env::new().await?;
    let mut c = e.db.pool.acquire().await?;
    for (name, labels) in [("note-ordinary", &[][..]), ("note-sensitive", &["mental_health"][..])] {
        let doc = e.device_file(&mut c, name).await?;
        let src = e.src_of(&mut c, doc).await?;
        let first = json!({"id": Uuid::new_v4(), "kind": "journal", "author_kind": "import", "src_id": src,
            "body": "Synthetic first note", "sensitivity": [], "status": "superseded",
            "recorded_at": "2026-05-02T10:00:00Z"});
        let first = e.row(&mut c, "note", first).await?;
        let later = json!({"id": Uuid::new_v4(), "kind": "journal", "author_kind": "person", "supersedes": first,
            "body": "Synthetic later note", "sensitivity": labels, "status": "current",
            "recorded_at": "2026-05-03T10:00:00Z"});
        e.row(&mut c, "note", later).await?;
    }
    drop(c);
    let bytes = |name: &str| format!("Synthetic device bytes {name}.");
    let no_summary = e.guardian(&["read:records", "read:sensitive"]).await?;
    let all = text(&e.archive(no_summary).await?);
    assert!(
        all.contains(&bytes("note-ordinary")),
        "an ordinary version closes nothing"
    );
    assert!(!all.contains(&bytes("note-sensitive")), "the file is in the export");
    for scopes in [
        &["read:summary", "read:records", "read:sensitive"][..],
        &["read:records", "read:wearables", "read:sensitive"][..],
    ] {
        let reach = e.guardian(scopes).await?;
        let all = text(&e.archive(reach).await?);
        assert!(all.contains(&bytes("note-sensitive")), "missing for {scopes:?}");
    }
    Ok(())
}

/// The breakdown of an import tells how much of the file was in an earlier one, which may be on another profile by now
/// (issue 631). For a caller who may not open every file, the row of the document holds the total alone. Every other
/// entry of the archive stays the same, so what an import reads back does too. A device's file follows the same rule
/// (issue 682).
#[tokio::test]
async fn i631_an_archive_without_the_breakdown_holds_the_total_and_differs_in_nothing_else() -> R {
    let e = Env::new().await?;
    let mut c = e.db.pool.acquire().await?;
    let import = json!({"accepted": 1, "queued": 2, "skipped": 40, "reasons": {"duplicate": 40, "unmapped": 2}});
    let flags = json!({"import": import, "apple_health": {"samples": 5, "duplicates": 7, "metrics": ["steps"]},
        "fit": {"activities": 1, "heart_rate_minutes": 30, "device": "Watch"}});
    let mut files = Vec::new();
    for (name, mime) in [
        ("bundle.json", Some("application/fhir+json")),
        ("watch.fit", ownhealth_core::documents::stored_mime("fit")),
    ] {
        let id = e.device_file(&mut c, name).await?;
        sqlx::query("update document set mime = $2, flags = $3 where id = $1")
            .bind(id)
            .bind(mime)
            .bind(&flags)
            .execute(&mut *c)
            .await?;
        files.push(id.to_string());
    }
    drop(c);
    let full = e.archive(ExportReach::FULL).await?;
    let limited = ExportReach {
        import_breakdown: false,
        ..ExportReach::FULL
    };
    let limited = e.archive(limited).await?;
    let told = |archive: &Archive| -> anyhow::Result<Vec<Value>> {
        let rows: Vec<Value> = archive["ownhealth/document.ndjson"]
            .iter()
            .map(|line| serde_json::from_str(line))
            .collect::<Result<_, _>>()?;
        Ok(files
            .iter()
            .flat_map(|id| rows.iter().filter(move |row| row["id"] == json!(id)))
            .map(|row| row["flags"].clone())
            .collect())
    };
    assert_eq!(told(&full)?, [flags.clone(), flags.clone()], "the full archive");
    let total = json!({
        "import": {"total": 43, "reasons": {}},
        "apple_health": {"total": 12, "metrics": ["steps"]},
        "fit": {"activities": 1, "device": "Watch"},
    });
    assert_eq!(
        told(&limited)?,
        [total.clone(), total],
        "the archive without the breakdown"
    );
    let changed = difference(&full, &limited);
    assert!(
        changed.len() == 1 && changed[0].starts_with("ownhealth/document.ndjson: "),
        "{changed:?}"
    );
    Ok(())
}

/// A FHIR file without an id of its own is named by the start of its digest, and what it held keeps that name in the
/// database, a result also for its report. When the file is closed, no entry of the archive has it, and an ordinary
/// result of the file is still there (#599).
#[tokio::test]
async fn a_result_of_a_closed_file_names_no_digest_of_it() -> R {
    ownhealth_ingest_structured::register();
    let e = Env::new().await?;
    let sodium = json!({"resourceType": "Observation", "id": "synthetic-sodium", "status": "final",
        "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category",
            "code": "laboratory"}]}],
        "code": {"coding": [{"system": "http://loinc.org", "code": "2951-2"}], "text": "Sodium"},
        "subject": {"reference": "Patient/synthetic-carmen"}, "effectiveDateTime": "2026-05-12T09:00:00+02:00",
        "valueQuantity": {"value": 141, "unit": "mmol/L", "system": "http://unitsofmeasure.org", "code": "mmol/L"}});
    let report = json!({"resourceType": "DiagnosticReport", "id": "synthetic-report", "status": "final",
        "code": {"text": "Synthetic panel"}, "subject": {"reference": "Patient/synthetic-carmen"},
        "result": [{"reference": "Observation/synthetic-sodium"}]});
    let patient = json!({"resourceType": "Patient", "id": "synthetic-carmen", "name": [{"text": "Carmen Ortega"}],
        "birthDate": "1955-01-30"});
    let bundle = json!({"resourceType": "Bundle", "type": "collection",
        "entry": [{"resource": patient}, {"resource": sodium}, {"resource": report}]})
    .to_string();

    let mut tx = e.db.pool.begin().await?;
    ownhealth_core::family::shared::lock_history(&mut tx, e.family.household_id).await?;
    let sha = e.blobs.put_bytes(BlobOwner::Profile(e.pid), bundle.as_bytes())?;
    let new = NewDocument {
        filename: Some("synthetic.json"),
        ..NewDocument::upload(
            e.family.household_id,
            Some(e.pid),
            &sha,
            "application/fhir+json",
            bundle.len() as i64,
        )
    };
    let file = create_document(&mut tx, &new).await?.id;
    ownhealth_ingest_structured::fhir::import_fhir(&mut tx, &e.blobs, file).await?;
    let name: String =
        sqlx::query_scalar("select report_key from observation where document_id = $1 and status = 'current'")
            .bind(file)
            .fetch_one(&mut *tx)
            .await?;
    tx.commit().await?;
    assert_eq!(name, format!("doc-{}/DiagnosticReport/synthetic-report", &sha[..12]));

    let trusted: Vec<&str> = PLAIN.into_iter().chain(["read:sensitive"]).collect();
    for closed in [false, true] {
        if closed {
            // one more fact of the same file, which only one of the two readers may read
            let mut c = e.db.pool.acquire().await?;
            let src = e.src_of(&mut c, file).await?;
            let fact = json!({
                "id": Uuid::new_v4(), "src_id": src, "text": "Synthetic labelled diagnosis", "status": "current",
                "sensitivity": ["mental_health"], "clinical_status": "active", "verification_status": "confirmed",
                "accepted_by": "person", "recorded_at": "2026-05-12T10:00:00Z", "fhir": {"resourceType": "Condition"},
            });
            e.row(&mut c, "condition", fact).await?;
        }
        for (reader, opens) in [(&PLAIN[..], !closed), (&trusted[..], true)] {
            let reach = e.guardian(reader).await?;
            let archive = e.archive(reach).await?;
            let results = archive["fhir/Observation.ndjson"].join(
                "
",
            );
            assert!(
                results.contains("2951-2"),
                "closed {closed}, opens {opens}: the result is gone"
            );
            assert_eq!(
                text(&archive).contains(&sha[..12]),
                opens,
                "closed {closed}, opens {opens}: the digest"
            );
        }
    }
    Ok(())
}
