//! Relatives from FHIR files as shared ancestors (#305, docs/design/shared-ancestor-sources.md):
//! tagged intake, versions and review choices, moves, retraction, copies, keep-local, and as-of
//! reads. Each test is also a positive control for the mutants of section 10.6: run the file with
//! `OWNHEALTH_MUTANT=M1` .. `M10` and at least one test must fail.

mod common;

use common::{Env, JSON, R, family, store_doc};
use ownhealth_core::Error;
use ownhealth_core::demo::Family;
use ownhealth_core::family::{self, Member, ancestors, intake, resolve, shared};
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::review::{self, ItemQuery, ReviewItem};
use ownhealth_ingest_structured::fhir::import_fhir;
use ownhealth_ingest_structured::retract::retract_document_facts;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

const BASE: &str = "https://fhir.synthetic.example/r4";
const REGISTER: &str = "urn:synthetic-register";

/// A great-grandfather as a file states him.
#[derive(Clone, Copy)]
struct Rel<'a> {
    id: &'a str,
    tag: Option<&'a str>,
    version: Option<&'a str>,
    died: &'a str,
    notes: Option<&'a str>,
}

const TOMAS: Rel<'static> = Rel {
    id: "tomas",
    tag: Some("tomas"),
    version: None,
    died: "1951",
    notes: None,
};

fn relative(r: Rel<'_>) -> Value {
    let mut v = json!({
        "resourceType": "FamilyMemberHistory", "id": r.id, "status": "completed",
        "patient": {"reference": "Patient/subject"}, "name": "Tomás Ortega", "deceasedDate": r.died,
        "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "GGRFTH"}]},
    });
    let mut meta = serde_json::Map::new();
    if let Some(code) = r.tag {
        meta.insert("tag".into(), json!([{"system": ancestors::FHIR_TAG, "code": code}]));
    }
    if let Some(version) = r.version {
        meta.insert("versionId".into(), json!(version));
    }
    if !meta.is_empty() {
        v["meta"] = Value::Object(meta);
    }
    if let Some(notes) = r.notes {
        v["note"] = json!([{"text": notes}]);
    }
    v
}

/// A file on `slug`'s profile. With a Patient identifier the relatives have a stream (the
/// `fullUrl` base, the identifier and the resource id); without one they are standalone.
async fn bundle(
    conn: &mut PgConnection,
    fam: &Family,
    slug: &str,
    patient: Option<&str>,
    rels: &[Rel<'_>],
) -> anyhow::Result<Value> {
    let person = ownhealth_core::access::get_profile(conn, fam.profile(slug))
        .await?
        .expect("profile");
    let mut subject = json!({
        "resourceType": "Patient", "id": "subject", "name": [{"text": person.display_name}],
        "birthDate": person.birth_date,
    });
    if let Some(value) = patient {
        subject["identifier"] = json!([{"system": REGISTER, "value": value}]);
    }
    let mut entries = vec![json!({"resource": subject})];
    for r in rels {
        let mut entry = json!({"resource": relative(*r)});
        if patient.is_some() {
            entry["fullUrl"] = json!(format!("{BASE}/FamilyMemberHistory/{}", r.id));
        }
        entries.push(entry);
    }
    Ok(json!({"resourceType": "Bundle", "type": "collection", "entry": entries}))
}

async fn upload(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    slug: &str,
    patient: Option<&str>,
    rels: &[Rel<'_>],
) -> anyhow::Result<(Uuid, ImportSummary)> {
    // a fresh Bundle.id makes every upload its own document, even with the same relatives
    let mut file = bundle(conn, fam, slug, patient, rels).await?;
    file["id"] = json!(Uuid::new_v4().to_string());
    let data = serde_json::to_vec(&file)?;
    let doc = store_doc(conn, &env.blobs, fam, slug, &data, "relatives.json", JSON).await?;
    let summary = import_fhir(conn, &env.blobs, doc).await?;
    Ok((doc, summary))
}

async fn open_items(conn: &mut PgConnection, doc: Uuid) -> anyhow::Result<Vec<ReviewItem>> {
    Ok(review::list_items(
        conn,
        &ItemQuery {
            document_id: Some(doc),
            status: Some("open".into()),
            ..ItemQuery::default()
        },
    )
    .await?
    .into_iter()
    .filter(|i| i.kind.starts_with("family_"))
    .collect())
}

async fn one_item(conn: &mut PgConnection, doc: Uuid, kind: &str) -> anyhow::Result<ReviewItem> {
    let items = open_items(conn, doc).await?;
    let [item] = items.as_slice() else {
        anyhow::bail!("expected one open item, got {items:?}");
    };
    assert_eq!(item.kind, kind);
    Ok(item.clone())
}

/// The shared relatives `profile` sees.
async fn shared_rows(conn: &mut PgConnection, profile: Uuid) -> anyhow::Result<Vec<Member>> {
    Ok(family::list(conn, profile, true)
        .await?
        .into_iter()
        .filter(|m| m.ancestor_id.is_some())
        .collect())
}

async fn the_shared(conn: &mut PgConnection, profile: Uuid) -> anyhow::Result<Member> {
    let rows = shared_rows(conn, profile).await?;
    let [row] = rows.as_slice() else {
        anyhow::bail!("expected one shared relative, got {rows:?}");
    };
    Ok(row.clone())
}

async fn count(conn: &mut PgConnection, sql: &'static str) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(sql).fetch_one(conn).await?)
}

/// The resolved death date of `ancestor` at `at`.
async fn death_at(conn: &mut PgConnection, ancestor: Uuid, at: shared::At) -> anyhow::Result<Option<String>> {
    let resolved = shared::resolved_at(conn, &[ancestor], at).await?;
    Ok(resolved
        .get(&ancestor)
        .and_then(|(r, _)| r.facts.get(&resolve::Unit::Death))
        .and_then(|d| d.get("date"))
        .and_then(Value::as_str)
        .map(String::from))
}

/// Approve with the digest the reviewer sees now.
async fn approve(
    conn: &mut PgConnection,
    item: &ReviewItem,
    user: Uuid,
    mut edits: Value,
) -> anyhow::Result<Vec<Uuid>> {
    let preview = intake::preview(conn, item, user, None).await?;
    edits["digest_seen"] = preview["digest"].clone();
    Ok(review::accept(conn, item.id, user, Some(&edits)).await?)
}

/// A tagged relative becomes one shared ancestor. Replays add nothing, a copy of the same file only
/// adds a citation, and another profile that imports the same person links the same ancestor after
/// a review. An untagged relative in the same file stays on the v1.0.4 local path.
#[tokio::test]
async fn a_tagged_relative_from_a_file_becomes_one_shared_ancestor() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    intake::install_sql_mutants(&mut tx).await?;
    let fam = family(&mut tx).await?;
    let (alex, lucia, user) = (fam.profile("alex"), fam.profile("lucia"), fam.user("alex"));
    let untagged = Rel {
        id: "uncle",
        tag: None,
        ..TOMAS
    };
    let (doc, summary) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS, untagged]).await?;
    assert_eq!((summary.accepted, summary.queued), (2, 0), "{summary:?}");
    let row = the_shared(&mut tx, alex).await?;
    assert_eq!(row.death_date.as_deref(), Some("1951"));
    assert_eq!(row.display_name.as_deref(), Some("Tomás Ortega"));
    let local: Vec<Member> = family::list(&mut tx, alex, true)
        .await?
        .into_iter()
        .filter(|m| m.ancestor_id.is_none() && m.relationship == "GGRFTH")
        .collect();
    assert_eq!(local.len(), 1, "the untagged relative stays local");
    assert_eq!(count(&mut tx, "select count(*) from family_ancestor").await?, 1);
    assert_eq!(count(&mut tx, "select count(*) from family_publication").await?, 1);
    assert_eq!(
        count(&mut tx, "select count(*) from family_source_observation").await?,
        2
    );

    // the same document again: nothing new
    let again = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!(again, summary, "a retry returns the stored summary");
    assert_eq!(count(&mut tx, "select count(*) from family_publication").await?, 1);

    // a copy of the file as a new document: a second citation of the same version
    let (_, copy) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    assert_eq!(copy.queued, 0, "{copy:?}");
    assert_eq!(count(&mut tx, "select count(*) from family_publication").await?, 2);
    assert_eq!(count(&mut tx, "select count(*) from family_ancestor").await?, 1);

    // Lucía's file names the same person: one review links him, never a second ancestor
    let (lucia_doc, held) = upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia"), &[TOMAS]).await?;
    assert_eq!((held.accepted, held.queued), (0, 1), "{held:?}");
    let item = one_item(&mut tx, lucia_doc, intake::LINK).await?;
    approve(&mut tx, &item, user, json!({})).await?;
    let linked = the_shared(&mut tx, lucia).await?;
    assert_eq!(linked.ancestor_id, row.ancestor_id);
    assert_eq!(linked.death_date.as_deref(), Some("1951"));
    assert_eq!(count(&mut tx, "select count(*) from family_ancestor").await?, 1);
    Ok(())
}

/// M2: two Patients of one source with the same resource id are two streams, so two relatives.
#[tokio::test]
async fn two_patients_of_one_source_keep_two_relatives() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    intake::install_sql_mutants(&mut tx).await?;
    let fam = family(&mut tx).await?;
    let first = Rel {
        tag: Some("first"),
        ..TOMAS
    };
    let second = Rel {
        tag: Some("second"),
        died: "1960",
        ..TOMAS
    };
    let (_, one) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-one"), &[first]).await?;
    let (_, two) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-two"), &[second]).await?;
    assert_eq!((one.queued, two.queued), (0, 0), "{one:?} {two:?}");
    assert_eq!(count(&mut tx, "select count(*) from family_ancestor").await?, 2);
    let mut deaths: Vec<String> = shared_rows(&mut tx, fam.profile("alex"))
        .await?
        .into_iter()
        .filter_map(|m| m.death_date)
        .collect();
    deaths.sort();
    assert_eq!(deaths, ["1951", "1960"]);
    Ok(())
}

/// A new version of a bound stream waits for approval. A person's edit in between makes the digest
/// the reviewer saw stale (409). A re-upload of an old version keeps its first rank (M4), and so does
/// it after the first upload is retracted (M6). A third version with the first version's content is
/// a new version (M7). A person's correction holds over every file (M3).
#[tokio::test]
async fn versions_wait_for_review_and_keep_their_first_rank() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    intake::install_sql_mutants(&mut tx).await?;
    let fam = family(&mut tx).await?;
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));
    let v1 = Rel {
        version: Some("1"),
        ..TOMAS
    };
    let (d1, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[v1]).await?;
    let ancestor = the_shared(&mut tx, alex).await?.ancestor_id.expect("shared");

    let v2 = Rel {
        version: Some("2"),
        died: "1952",
        ..TOMAS
    };
    let (d2, held) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[v2]).await?;
    assert_eq!((held.accepted, held.queued), (0, 1), "{held:?}");
    let item = one_item(&mut tx, d2, intake::CHANGE).await?;
    assert_eq!(
        the_shared(&mut tx, alex).await?.death_date.as_deref(),
        Some("1951"),
        "facts change only after approval"
    );

    // a person's edit after the item was queued: the digest it carries is stale
    let current = the_shared(&mut tx, alex).await?;
    let mut edit = family::MemberIn::new(alex, "GGRFTH");
    edit.display_name = current.display_name.clone();
    edit.deceased = true;
    edit.death_date = Some("1951".into());
    edit.notes = Some("Checked against a fictional register".into());
    ancestors::correct(&mut tx, &current, &edit, user).await?;
    let mut stale = sqlx::Connection::begin(&mut *tx).await?;
    let refused = review::accept(&mut stale, item.id, user, None).await;
    assert!(matches!(refused, Err(Error::Lifecycle(_))), "{refused:?}");
    stale.rollback().await?;
    approve(&mut tx, &item, user, json!({})).await?;
    let row = the_shared(&mut tx, alex).await?;
    assert_eq!(row.death_date.as_deref(), Some("1952"));
    assert_eq!(row.notes.as_deref(), Some("Checked against a fictional register"));

    // M4: a re-upload of version 1 publishes on its first rank and does not replace version 2
    let (d3, replay) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[v1]).await?;
    assert_eq!((replay.accepted, replay.queued), (1, 0), "{replay:?}");
    assert_eq!(the_shared(&mut tx, alex).await?.death_date.as_deref(), Some("1952"));

    // M6: retracting the first upload of version 1 keeps its rank
    retract_document_facts(&mut tx, d1, "synthetic withdrawal").await?;
    assert_eq!(the_shared(&mut tx, alex).await?.death_date.as_deref(), Some("1952"));
    assert_eq!(
        death_at(&mut tx, ancestor, shared::At::Current).await?.as_deref(),
        Some("1952")
    );

    // M7: version 3 carries version 1's content and is still a new version
    let v3 = Rel {
        version: Some("3"),
        ..TOMAS
    };
    let (d4, third) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[v3]).await?;
    assert_eq!((third.accepted, third.queued), (0, 1), "{third:?}");
    let item = one_item(&mut tx, d4, intake::CHANGE).await?;
    approve(&mut tx, &item, user, json!({"choices": {"death": "take"}})).await?;
    assert_eq!(the_shared(&mut tx, alex).await?.death_date.as_deref(), Some("1951"));

    // M3: a person's correction holds over the files
    let current = the_shared(&mut tx, alex).await?;
    let mut edit = family::MemberIn::new(alex, "GGRFTH");
    edit.display_name = current.display_name.clone();
    edit.deceased = true;
    edit.death_date = Some("1949".into());
    edit.notes = current.notes.clone();
    ancestors::correct(&mut tx, &current, &edit, user).await?;
    assert_eq!(the_shared(&mut tx, alex).await?.death_date.as_deref(), Some("1949"));
    retract_document_facts(&mut tx, d3, "synthetic withdrawal").await?;
    assert_eq!(the_shared(&mut tx, alex).await?.death_date.as_deref(), Some("1949"));
    Ok(())
}

/// M1: a file moved to another profile and back does not revive its old placement's publication;
/// the item queued while it sat on the other profile closes as "file moved".
#[tokio::test]
async fn a_moved_file_stops_feeding_its_old_profile() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    intake::install_sql_mutants(&mut tx).await?;
    let fam = family(&mut tx).await?;
    let (alex, sam, user) = (fam.profile("alex"), fam.profile("sam"), fam.user("alex"));
    let (doc, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    let ancestor = the_shared(&mut tx, alex).await?.ancestor_id.expect("shared");
    let mv = async |tx: &mut PgConnection, to: Uuid| -> anyhow::Result<()> {
        let household: Uuid = sqlx::query_scalar("select household_id from document where id = $1")
            .bind(doc)
            .fetch_one(&mut *tx)
            .await?;
        shared::lock_history(&mut *tx, household).await?;
        intake::close(&mut *tx, doc, "moved").await?;
        sqlx::query("update document set profile_id = $1 where id = $2")
            .bind(to)
            .bind(doc)
            .execute(&mut *tx)
            .await?;
        intake::reroute_document(&mut *tx, doc, to).await?;
        Ok(())
    };
    mv(&mut tx, sam).await?;
    assert!(
        shared_rows(&mut tx, alex).await?.is_empty(),
        "the moved file no longer feeds Alex"
    );
    let on_sam = one_item(&mut tx, doc, intake::LINK).await?;
    mv(&mut tx, alex).await?;
    assert!(
        shared_rows(&mut tx, alex).await?.is_empty(),
        "the old placement's publication does not revive"
    );
    assert_eq!(death_at(&mut tx, ancestor, shared::At::Current).await?, None);
    // the item queued on Sam closes: its file left
    let ids = review::accept(&mut tx, on_sam.id, user, None).await?;
    assert!(ids.is_empty());
    let status: String = sqlx::query_scalar("select status from review_item where id = $1")
        .bind(on_sam.id)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(status, "rejected");
    // the move back asks again on Alex; approving resumes the relative there
    let back = one_item(&mut tx, doc, intake::CHANGE).await?;
    approve(&mut tx, &back, user, json!({})).await?;
    assert_eq!(the_shared(&mut tx, alex).await?.death_date.as_deref(), Some("1951"));
    Ok(())
}

/// M5: an item whose stream the profile now keeps local is not approved, and never makes a second
/// ancestor.
#[tokio::test]
async fn a_stale_target_never_makes_a_second_ancestor() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    intake::install_sql_mutants(&mut tx).await?;
    let fam = family(&mut tx).await?;
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));
    upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia"), &[TOMAS]).await?;
    let differs = Rel { died: "1950", ..TOMAS };
    let (d1, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[differs]).await?;
    let (d2, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[differs]).await?;
    let first = one_item(&mut tx, d1, intake::LINK).await?;
    let second = one_item(&mut tx, d2, intake::LINK).await?;
    // keep the second local: the stream now stays on Alex's profile
    let kept = review::accept(&mut tx, second.id, user, Some(&json!({"keep_local": true}))).await?;
    assert_eq!(kept.len(), 1);
    let local = family::get(&mut tx, kept[0]).await?.expect("local relative");
    assert_eq!((local.profile_id, local.ancestor_id), (alex, None));
    let refused = review::accept(&mut tx, first.id, user, None).await;
    assert!(
        matches!(&refused, Err(Error::Review(m)) if m.contains("keeps this relative local")),
        "{refused:?}"
    );
    assert_eq!(count(&mut tx, "select count(*) from family_ancestor").await?, 1);
    assert!(shared_rows(&mut tx, alex).await?.is_empty());
    Ok(())
}

/// M9: a choice of a standalone file follows its verified copy after the original is retracted.
#[tokio::test]
async fn a_choice_follows_the_copy_of_a_standalone_file() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    intake::install_sql_mutants(&mut tx).await?;
    let fam = family(&mut tx).await?;
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));
    upload(&mut tx, &env, &fam, "alex", None, &[TOMAS]).await?;
    assert_eq!(
        count(&mut tx, "select count(*) from family_source_binding").await?,
        0,
        "no stream, no binding"
    );
    let later = Rel { died: "1952", ..TOMAS };
    let (original, _) = upload(&mut tx, &env, &fam, "alex", None, &[later]).await?;
    let item = one_item(&mut tx, original, intake::LINK).await?;
    approve(&mut tx, &item, user, json!({"choices": {"death": "take"}})).await?;
    assert_eq!(the_shared(&mut tx, alex).await?.death_date.as_deref(), Some("1952"));

    let mut copied = bundle(&mut tx, &fam, "alex", None, &[later]).await?;
    copied["id"] = json!("synthetic-copy");
    let data = serde_json::to_vec(&copied)?;
    let copy = store_doc(&mut tx, &env.blobs, &fam, "alex", &data, "copy.json", JSON).await?;
    let routed = intake::copy_document(&mut tx, original, copy).await?;
    assert!(
        matches!(routed.as_slice(), [intake::Routed::Published { created: false, .. }]),
        "{routed:?}"
    );
    retract_document_facts(&mut tx, original, "synthetic withdrawal").await?;
    assert_eq!(the_shared(&mut tx, alex).await?.death_date.as_deref(), Some("1952"));
    Ok(())
}

/// M10: a new version whose content keeps a field's value can still change which support wins it,
/// so the review offers that field too.
#[tokio::test]
async fn a_rank_change_alone_puts_a_field_on_offer() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    intake::install_sql_mutants(&mut tx).await?;
    let fam = family(&mut tx).await?;
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));
    let x1 = Rel {
        version: Some("1"),
        notes: Some("from the register"),
        ..TOMAS
    };
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[x1]).await?;
    let ancestor = the_shared(&mut tx, alex).await?.ancestor_id.expect("shared");
    // Lucía's file says other notes; approving it and releasing the notes leaves default selection
    let y = Rel {
        notes: Some("from the parish"),
        ..TOMAS
    };
    let (lucia_doc, _) = upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia"), &[y]).await?;
    let item = one_item(&mut tx, lucia_doc, intake::LINK).await?;
    approve(&mut tx, &item, user, json!({})).await?;
    shared::lock_history(&mut tx, fam.household_id).await?;
    ancestors::lock(&mut tx, &[ancestor]).await?;
    shared::author(
        &mut tx,
        ancestor,
        &shared::ChangeSet {
            actor: Some(user),
            reason: Some("release"),
            ..shared::ChangeSet::default()
        },
        &[(resolve::Unit::Notes, resolve::Op::Release)],
    )
    .await?;
    assert_eq!(
        the_shared(&mut tx, alex).await?.notes.as_deref(),
        Some("from the register"),
        "the lower rank wins by default"
    );
    // version 2 keeps the notes and corrects the death: its new rank would hand the notes to Lucía's file
    let x2 = Rel {
        version: Some("2"),
        died: "1952",
        ..x1
    };
    let (d2, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[x2]).await?;
    let item = one_item(&mut tx, d2, intake::CHANGE).await?;
    let preview = intake::preview(&mut tx, &item, user, None).await?;
    let fields: Vec<&str> = preview["fields"]
        .as_array()
        .expect("fields")
        .iter()
        .filter_map(|f| f["field"].as_str())
        .collect();
    assert!(fields.contains(&"death"), "{preview}");
    assert!(
        fields.contains(&"notes"),
        "a rank change alone puts notes on offer: {preview}"
    );
    approve(&mut tx, &item, user, json!({"choices": {"notes": "keep"}})).await?;
    let row = the_shared(&mut tx, alex).await?;
    assert_eq!(row.death_date.as_deref(), Some("1952"));
    assert_eq!(row.notes.as_deref(), Some("from the register"));
    Ok(())
}

/// M8 (section 10.5, late commit): a writer adds history and pauses before commit; a reader
/// captures the head meanwhile. After the commit the old token still reads the old inputs, and a
/// new token reads the change.
#[tokio::test]
async fn an_old_history_token_never_admits_a_late_commit() -> R {
    let env = Env::new().await?;
    let mut setup = env.tx().await?;
    let fam = family(&mut setup).await?;
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));
    upload(&mut setup, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    let ancestor = the_shared(&mut setup, alex).await?.ancestor_id.expect("shared");
    setup.commit().await?;

    for writer_kind in ["correction", "publication"] {
        let mut writer = env.tx().await?;
        let before = death_at(&mut writer, ancestor, shared::At::Current).await?;
        let wanted = if writer_kind == "correction" { "1940" } else { "1945" };
        match writer_kind {
            "correction" => {
                let current = the_shared(&mut writer, alex).await?;
                let mut edit = family::MemberIn::new(alex, "GGRFTH");
                edit.display_name = current.display_name.clone();
                edit.deceased = true;
                edit.death_date = Some(wanted.into());
                ancestors::correct(&mut writer, &current, &edit, user).await?;
            }
            _ => {
                let v = Rel {
                    version: Some("late"),
                    died: wanted,
                    ..TOMAS
                };
                let (doc, _) = upload(&mut writer, &env, &fam, "alex", Some("synthetic-alex"), &[v]).await?;
                let item = one_item(&mut writer, doc, intake::CHANGE).await?;
                approve(&mut writer, &item, user, json!({})).await?;
            }
        }
        // the reader captures the head while the writer has not committed
        let mut reader = env.tx().await?;
        let token = shared::capture(&mut reader, fam.household_id).await?;
        reader.commit().await?;
        writer.commit().await?;

        let mut after = env.tx().await?;
        assert_eq!(
            death_at(&mut after, ancestor, token.at()).await?,
            before,
            "{writer_kind}: the old token reads what the reader could see"
        );
        let fresh = shared::capture(&mut after, fam.household_id).await?;
        assert_eq!(
            death_at(&mut after, ancestor, fresh.at()).await?.as_deref(),
            Some(wanted)
        );
        after.rollback().await?;
    }
    Ok(())
}

/// Text of `n` bytes with no repeats a compressor could fold.
fn unrepeated(n: usize) -> String {
    use sha2::{Digest, Sha256};
    let mut out = String::new();
    let mut h = Sha256::digest(b"synthetic");
    while out.len() < n {
        h = Sha256::digest(h);
        out.push_str(&hex::encode(h));
    }
    out.truncate(n);
    out
}

/// An ordinary untagged bundle whose Patient identifier and Bundle.id hold several kilobytes still
/// imports its relative on the v1.0.4 local path: no stream or locator too long for an index makes
/// the observation's insert fail and roll the import back (#305 review, finding 13).
#[tokio::test]
async fn long_identifiers_never_break_an_untagged_import() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    let untagged = Rel { tag: None, ..TOMAS };
    let long_patient = unrepeated(6000);
    let mut file = bundle(&mut tx, &fam, "alex", Some(&long_patient), &[untagged]).await?;
    file["id"] = json!(unrepeated(6000));
    let data = serde_json::to_vec(&file)?;
    let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &data, "relatives.json", JSON).await?;
    let summary = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((summary.accepted, summary.queued), (1, 0), "{summary:?}");
    let local: Vec<Member> = family::list(&mut tx, alex, true)
        .await?
        .into_iter()
        .filter(|m| m.ancestor_id.is_none())
        .collect();
    assert_eq!(local.len(), 1, "{local:?}");
    let standalone: bool = sqlx::query_scalar(
        "select ns is null and standalone_id is not null from family_source_observation where document_id = $1",
    )
    .bind(doc)
    .fetch_one(&mut *tx)
    .await?;
    assert!(standalone, "a stream with an over-long part stands alone");
    // a replay finds its observation again
    let again = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((again.accepted, again.queued), (1, 0), "{again:?}");
    assert_eq!(
        count(&mut tx, "select count(*) from family_source_observation").await?,
        1
    );
    Ok(())
}
