//! Relatives from FHIR files as shared ancestors (#305, docs/design/shared-ancestor-sources.md):
//! tagged intake, versions and review choices, moves, retraction, copies, keep-local, and as-of
//! reads. Each test is also a positive control for the mutants of section 10.6: run the file with
//! `OWNHEALTH_MUTANT=M1` .. `M10` and at least one test must fail.

mod common;

// Every assertion in this file carries the marker `scripts/family-mutants.sh` looks for: a mutant
// counts as caught only when a named test fails on one of its assertions, never when its setup
// returns an error (`?`) or panics elsewhere (#305 review round 2, finding 15).
macro_rules! assert {
    ($cond:expr $(,)?) => {
        ::std::assert!($cond, "MUTANT-CAUGHT: {}", stringify!($cond))
    };
    ($cond:expr, $($arg:tt)+) => {
        ::std::assert!($cond, "MUTANT-CAUGHT: {}", format_args!($($arg)+))
    };
}
macro_rules! assert_eq {
    ($a:expr, $b:expr $(,)?) => {
        ::std::assert_eq!($a, $b, "MUTANT-CAUGHT")
    };
    ($a:expr, $b:expr, $($arg:tt)+) => {
        ::std::assert_eq!($a, $b, "MUTANT-CAUGHT: {}", format_args!($($arg)+))
    };
}

use common::{Env, JSON, R, family, store_doc};
use ownhealth_core::Error;
use ownhealth_core::demo::Family;
use ownhealth_core::family::{self, Member, ancestors, intake, resolve, shared};
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::review::{self, ItemQuery, ReviewItem};
use ownhealth_core::testing::OpensEverySource;
use ownhealth_ingest_structured::fhir::import_fhir;
use ownhealth_ingest_structured::retract::{lock_export_of, retract_document_facts_as_system};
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

/// The test's household in its own uncommitted transaction, where the test then runs what the app runs
/// in several (an upload, its import, an approval, a move and the re-import): every row the test locks
/// is one this transaction created, so no other transaction can wait on it, and the review order check
/// stops refusing for the rest of the transaction (as for the demo seed, `lock_set::own_rows_only`).
async fn own_family(tx: &mut PgConnection) -> anyhow::Result<Family> {
    let fam = family(&mut *tx).await?;
    ownhealth_core::lock_set::own_rows_only(&mut *tx).await?;
    Ok(fam)
}

async fn upload(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    slug: &str,
    patient: Option<&str>,
    rels: &[Rel<'_>],
) -> anyhow::Result<(Uuid, ImportSummary)> {
    // the negative control of the mutant gate: a broken fixture, which must never count as a kill
    if std::env::var("OWNHEALTH_MUTANT").as_deref() == Ok("MF") {
        anyhow::bail!("fixture mutant MF: the upload helper refuses");
    }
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

/// The kinds of every open review item of a document, family or not.
async fn open_kinds(conn: &mut PgConnection, doc: Uuid) -> anyhow::Result<Vec<String>> {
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
    .map(|i| i.kind)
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
    let fam = own_family(&mut tx).await?;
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
    let mut repeat = summary.clone();
    repeat.reasons.insert("already_imported".into(), 1);
    assert_eq!(
        again, repeat,
        "the same file returns the stored counts, marked as a repeat"
    );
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

    // a person's edit after the reviewer's preview: the digest the reviewer saw is stale
    let seen = intake::preview(&mut tx, &item, user, None).await?;
    let current = the_shared(&mut tx, alex).await?;
    let mut edit = family::MemberIn::new(alex, "GGRFTH");
    edit.display_name = current.display_name.clone();
    edit.deceased = true;
    edit.death_date = Some("1951".into());
    edit.notes = Some("Checked against a fictional register".into());
    ancestors::correct(&mut tx, &current, &edit, user).await?;
    let mut stale = sqlx::Connection::begin(&mut *tx).await?;
    let old = json!({"digest_seen": seen["digest"]});
    let refused = review::accept(&mut stale, item.id, user, Some(&old)).await;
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
    retract_document_facts_as_system(&mut tx, d1, "synthetic withdrawal").await?;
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
    retract_document_facts_as_system(&mut tx, d3, "synthetic withdrawal").await?;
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
    let fam = own_family(&mut tx).await?;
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
    let fam = own_family(&mut tx).await?;
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));
    upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia"), &[TOMAS]).await?;
    let differs = Rel { died: "1950", ..TOMAS };
    let (d1, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[differs]).await?;
    let (d2, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[differs]).await?;
    let first = one_item(&mut tx, d1, intake::LINK).await?;
    let second = one_item(&mut tx, d2, intake::LINK).await?;
    // keep the second local: the stream now stays on Alex's profile
    let keep = intake::preview(&mut tx, &second, user, None).await?["keep_digest"].clone();
    let edits = json!({"keep_local": true, "digest_seen": keep});
    let kept = review::accept(&mut tx, second.id, user, Some(&edits)).await?;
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

/// A relative a file marks with our generic restriction, as an export writes a relative sensitive
/// only through its files, stays closed to an ordinary reader when the reviewer keeps it local: the
/// local row carries the restriction and its stored FHIR exports it again (#305 review round 5).
#[tokio::test]
async fn a_restricted_relative_kept_local_stays_restricted() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));
    upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia"), &[TOMAS]).await?;
    let differs = Rel { died: "1950", ..TOMAS };
    let mut file = bundle(&mut tx, &fam, "alex", Some("synthetic-alex"), &[differs]).await?;
    file["id"] = json!(Uuid::new_v4().to_string());
    family::mark_restricted(&mut file["entry"][1]["resource"]);
    let data = serde_json::to_vec(&file)?;
    let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &data, "relatives.json", JSON).await?;
    import_fhir(&mut tx, &env.blobs, doc).await?;
    let item = one_item(&mut tx, doc, intake::LINK).await?;
    let keep = intake::preview(&mut tx, &item, user, None).await?["keep_digest"].clone();
    let kept = review::accept(
        &mut tx,
        item.id,
        user,
        Some(&json!({"keep_local": true, "digest_seen": keep})),
    )
    .await?;
    assert_eq!(kept.len(), 1, "positive control: kept local");
    let all = family::list(&mut tx, alex, true).await?;
    assert_eq!(all.len(), 1, "positive control: the relative is there: {all:?}");
    assert!(all[0].sensitivity.is_empty(), "no clinical label is invented");
    assert!(
        family::list(&mut tx, alex, false).await?.is_empty(),
        "the kept relative is readable without sensitive access"
    );
    let stored: Value = sqlx::query_scalar("select fhir from family_member where id = $1")
        .bind(kept[0])
        .fetch_one(&mut *tx)
        .await?;
    assert!(
        family::restricted(&stored),
        "its stored FHIR drops the restriction: {stored}"
    );
    Ok(())
}

/// A local relative never carries a manual link version: the check holds for a row with no link kind
/// too, not only for a shared one (#305 review round 5).
#[tokio::test]
async fn a_local_relative_never_takes_a_manual_link_version() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    let untagged = Rel { tag: None, ..TOMAS };
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[untagged]).await?;
    let local = family::list(&mut tx, alex, true).await?;
    let [local] = local.as_slice() else {
        anyhow::bail!("expected one local relative, got {local:?}");
    };
    assert_eq!(local.ancestor_id, None, "positive control: a local relative");
    let copy = "insert into family_member (profile_id, relationship, display_name, src_id, accepted_by, fhir, \
                deceased, manual_in) \
                select profile_id, relationship, display_name, src_id, accepted_by, fhir, deceased, $2 \
                from family_member where id = $1";
    // positive control: the same copy without a link version is accepted
    let mut sp = sqlx::Connection::begin(&mut *tx).await?;
    sqlx::query(copy)
        .bind(local.id)
        .bind(None::<i64>)
        .execute(&mut *sp)
        .await?;
    sp.rollback().await?;
    let mut sp = sqlx::Connection::begin(&mut *tx).await?;
    let refused = sqlx::query(copy)
        .bind(local.id)
        .bind(Some(0_i64))
        .execute(&mut *sp)
        .await;
    sp.rollback().await?;
    assert!(
        refused
            .as_ref()
            .is_err_and(|e| e.to_string().contains("family_member_manual_in")),
        "a local row took a manual link version: {refused:?}"
    );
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
    retract_document_facts_as_system(&mut tx, original, "synthetic withdrawal").await?;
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
    let fam = own_family(&mut tx).await?;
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

/// Finding 2 of the #305 review: Sam's own export uploaded to Alex's profile is not Alex's file. Its
/// tagged relative must not become a shared ancestor on Alex's tree; it waits for review on the
/// local path, as in v1.0.4.
#[tokio::test]
async fn another_persons_file_never_feeds_a_shared_ancestor() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let mut file = bundle(&mut tx, &fam, "sam", Some("synthetic-sam"), &[TOMAS]).await?;
    file["id"] = json!(Uuid::new_v4().to_string());
    let data = serde_json::to_vec(&file)?;
    let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &data, "relatives.json", JSON).await?;
    let summary = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((summary.accepted, summary.queued), (0, 1), "{summary:?}");
    assert_eq!(count(&mut tx, "select count(*) from family_ancestor").await?, 0);
    assert!(shared_rows(&mut tx, fam.profile("alex")).await?.is_empty());
    assert!(
        open_items(&mut tx, doc).await?.is_empty(),
        "no shared-relative review item"
    );
    let held = review::list_items(
        &mut tx,
        &ItemQuery {
            document_id: Some(doc),
            status: Some("open".into()),
            ..ItemQuery::default()
        },
    )
    .await?;
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(held[0].kind, "fhir_unmapped");
    Ok(())
}

/// The mutant job's proof that a run reached the database: it does the setup every family test
/// does and reads one row. `scripts/family-mutants.sh` counts a mutant as caught only when this
/// test passed in the same run, so a database that is down never counts as a kill.
#[tokio::test]
async fn mutant_canary_database_answers() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    intake::install_sql_mutants(&mut tx).await?;
    family(&mut tx).await?;
    let one: i32 = sqlx::query_scalar("select 1").fetch_one(&mut *tx).await?;
    assert_eq!(one, 1);
    Ok(())
}

/// An approval run in a savepoint that is rolled back: the error it returned, or None when it
/// passed.
async fn try_accept(conn: &mut PgConnection, item: Uuid, user: Uuid, edits: Value) -> anyhow::Result<Option<Error>> {
    let mut savepoint = sqlx::Connection::begin(&mut *conn).await?;
    let out = review::accept(&mut savepoint, item, user, Some(&edits)).await;
    savepoint.rollback().await?;
    Ok(out.err())
}

/// Move `doc` to `to` the way a SMART Health Card moves: capture pending family items, dismiss
/// open items on the source profile, close the old placement, and reroute with the captured state.
async fn move_file(conn: &mut PgConnection, doc: Uuid, to: Uuid) -> R {
    let household: Uuid = sqlx::query_scalar("select household_id from document where id = $1")
        .bind(doc)
        .fetch_one(&mut *conn)
        .await?;
    shared::lock_history(&mut *conn, household).await?;
    let pending = intake::pending_before_move(&mut *conn, doc, None).await?;
    sqlx::query(
        "update review_item set status = 'dismissed', decided_at = now(),
         decision_reason = 'document moved to another profile'
         where document_id = $1 and status = 'open'",
    )
    .bind(doc)
    .execute(&mut *conn)
    .await?;
    intake::close(&mut *conn, doc, "moved").await?;
    sqlx::query("update document set profile_id = $1 where id = $2")
        .bind(to)
        .bind(doc)
        .execute(&mut *conn)
        .await?;
    intake::reroute_document_with(&mut *conn, doc, to, &pending).await?;
    Ok(())
}

/// The kinds of the open family items of `doc` on `profile`.
async fn asked_on(conn: &mut PgConnection, doc: Uuid, profile: Uuid) -> anyhow::Result<Vec<String>> {
    Ok(open_items(conn, doc)
        .await?
        .into_iter()
        .filter(|i| i.profile_id == Some(profile))
        .map(|i| i.kind)
        .collect())
}

/// Finding 7 of the #305 review: an approval previewed before the profile unlinked the relative
/// does not link it again. A fresh preview says the approval links it again, and approving that is
/// the current decision.
#[tokio::test]
async fn an_unlink_after_the_preview_sends_the_approval_back() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));
    let v1 = Rel {
        version: Some("1"),
        ..TOMAS
    };
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[v1]).await?;
    let row = the_shared(&mut tx, alex).await?;
    // Lucía holds the relative too, so Alex stays its editor after the unlink
    let (lucia_doc, _) = upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia"), &[v1]).await?;
    let link = one_item(&mut tx, lucia_doc, intake::LINK).await?;
    approve(&mut tx, &link, user, json!({})).await?;
    let v2 = Rel {
        version: Some("2"),
        died: "1952",
        ..TOMAS
    };
    let (d2, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[v2]).await?;
    let item = one_item(&mut tx, d2, intake::CHANGE).await?;
    let seen = intake::preview(&mut tx, &item, user, None).await?;
    assert_eq!(seen["relinks"], json!(false), "{seen}");

    family::retract(&mut tx, row.id, "synthetic unlink").await?;
    assert!(shared_rows(&mut tx, alex).await?.is_empty());
    let refused = try_accept(&mut tx, item.id, user, json!({"digest_seen": seen["digest"]})).await?;
    assert!(matches!(refused, Some(Error::Lifecycle(_))), "{refused:?}");

    let fresh = intake::preview(&mut tx, &item, user, None).await?;
    assert_eq!(fresh["relinks"], json!(true), "{fresh}");
    let edits = json!({"digest_seen": fresh["digest"]});
    review::accept(&mut tx, item.id, user, Some(&edits)).await?;
    assert_eq!(the_shared(&mut tx, alex).await?.death_date.as_deref(), Some("1952"));
    Ok(())
}

/// Finding 8 of the #305 review: keeping a new version of a bound stream on the profile retires
/// the stream's binding to the shared relative, so the next file of the stream stays local too. A
/// keep decision with no digest of the binding it was made on is sent back.
#[tokio::test]
async fn keeping_a_bound_stream_local_keeps_its_next_file_local() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));
    let v1 = Rel {
        version: Some("1"),
        ..TOMAS
    };
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[v1]).await?;
    let v2 = Rel {
        version: Some("2"),
        died: "1952",
        ..TOMAS
    };
    let (d2, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[v2]).await?;
    let item = one_item(&mut tx, d2, intake::CHANGE).await?;
    let keep = intake::preview(&mut tx, &item, user, None).await?["keep_digest"].clone();
    let refused = try_accept(&mut tx, item.id, user, json!({"keep_local": true})).await?;
    assert!(matches!(refused, Some(Error::Lifecycle(_))), "{refused:?}");

    let kept = review::accept(
        &mut tx,
        item.id,
        user,
        Some(&json!({"keep_local": true, "digest_seen": keep})),
    )
    .await?;
    assert_eq!(kept.len(), 1);
    let bound: Vec<Option<Uuid>> = sqlx::query_scalar(
        "select ancestor_id from family_source_binding where profile_id = $1 and retired_at is null",
    )
    .bind(alex)
    .fetch_all(&mut *tx)
    .await?;
    assert_eq!(bound, vec![None], "the stream now stays on the profile");

    let v3 = Rel {
        version: Some("3"),
        died: "1953",
        ..TOMAS
    };
    let (d3, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[v3]).await?;
    assert!(
        open_items(&mut tx, d3).await?.is_empty(),
        "the next file asks nothing about the shared relative"
    );
    assert_eq!(count(&mut tx, "select count(*) from family_publication").await?, 1);
    Ok(())
}

/// Finding 6 of the #305 review: a conflict's approval names one of the values its preview
/// offered and sends the preview's digest. A value nobody offered, an approval with no digest, and
/// one made before a file changed the values are refused.
#[tokio::test]
async fn a_conflict_takes_only_a_value_its_current_preview_offered() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let user = fam.user("alex");
    // Alex's file makes the relative (1951); three more streams each give another death year, and
    // the reviewer takes each one, so the last one taken decides
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    let mut docs = Vec::new();
    for (slug, patient, died) in [
        ("lucia", "synthetic-lucia", "1950"),
        ("lucia", "synthetic-lucia-b", "1948"),
        ("alex", "synthetic-alex-b", "1949"),
    ] {
        let (doc, _) = upload(&mut tx, &env, &fam, slug, Some(patient), &[Rel { died, ..TOMAS }]).await?;
        let item = one_item(&mut tx, doc, intake::LINK).await?;
        approve(&mut tx, &item, user, json!({"choices": {"death": "take"}})).await?;
        docs.push(doc);
    }
    // the file that decided leaves: 1951, 1950 and 1948 disagree and nobody chose between them
    retract_document_facts_as_system(&mut tx, docs[2], "synthetic withdrawal").await?;
    // the item on Alex's profile, which keeps showing the relative while Lucía's files leave below
    let id: Uuid = sqlx::query_scalar(
        "select id from review_item where kind = 'family_conflict' and status = 'open' and profile_id = $1",
    )
    .bind(fam.profile("alex"))
    .fetch_one(&mut *tx)
    .await?;
    let item = review::get_item(&mut tx, id).await?.expect("conflict");
    let preview = intake::preview_conflict(&mut tx, &item, user).await?;
    assert_eq!(preview["conflicts"][0]["field"], json!("death"), "{preview}");
    let offered = preview["conflicts"][0]["values"][1].clone();
    let choose = |value: Value| json!({"digest_seen": preview["digest"], "choices": {"death": {"value": value}}});

    let stray = try_accept(&mut tx, id, user, choose(json!({"date": "1900"}))).await?;
    assert!(matches!(stray, Some(Error::Invalid(_))), "{stray:?}");
    let blind = try_accept(&mut tx, id, user, json!({"choices": {"death": {"value": offered}}})).await?;
    assert!(matches!(blind, Some(Error::Lifecycle(_))), "{blind:?}");
    assert!(try_accept(&mut tx, id, user, choose(offered.clone())).await?.is_none());

    // a file event after the preview: one of Lucía's files leaves; 1951 and 1950 still disagree, so
    // the item stays open and refuses an approval made against the old values
    retract_document_facts_as_system(&mut tx, docs[1], "synthetic withdrawal").await?;
    let stale = try_accept(&mut tx, id, user, choose(offered.clone())).await?;
    assert!(matches!(stale, Some(Error::Lifecycle(_))), "{stale:?}");

    // her other file leaves too: only 1951 is left, the files no longer disagree and the item closes
    retract_document_facts_as_system(&mut tx, docs[0], "synthetic withdrawal").await?;
    let (status, reason): (String, Option<String>) =
        sqlx::query_as("select status, decision_reason from review_item where id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(
        (status.as_str(), reason.as_deref()),
        ("rejected", Some(intake::SETTLED))
    );
    let closed = try_accept(&mut tx, id, user, choose(offered)).await?;
    assert!(matches!(closed, Some(Error::Review(_))), "{closed:?}");
    Ok(())
}

/// A conflict asks on every profile that shows the relative, not only on the one with the lowest
/// id: an editor who reads the files through any of those profiles can decide, and deciding on one
/// closes the others (#305 review round 4, finding 2).
#[tokio::test]
async fn a_conflict_asks_on_every_profile_that_shows_the_relative() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (alex, lucia, user) = (fam.profile("alex"), fam.profile("lucia"), fam.user("alex"));
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    let mut docs = Vec::new();
    for (slug, patient, died) in [
        ("lucia", "synthetic-lucia", "1950"),
        ("alex", "synthetic-alex-b", "1949"),
    ] {
        let (doc, _) = upload(&mut tx, &env, &fam, slug, Some(patient), &[Rel { died, ..TOMAS }]).await?;
        let item = one_item(&mut tx, doc, intake::LINK).await?;
        approve(&mut tx, &item, user, json!({"choices": {"death": "take"}})).await?;
        docs.push(doc);
    }
    retract_document_facts_as_system(&mut tx, docs[1], "synthetic withdrawal").await?;
    let asked: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "select id, profile_id from review_item where kind = 'family_conflict' and status = 'open'
          order by profile_id",
    )
    .fetch_all(&mut *tx)
    .await?;
    let mut on: Vec<Uuid> = asked.iter().filter_map(|(_, p)| *p).collect();
    let mut want = vec![alex, lucia];
    on.sort();
    want.sort();
    assert_eq!(on, want, "one item on each profile that shows the relative");

    // a later file event asks nothing new while both items are open
    let ancestor = the_shared(&mut tx, alex).await?.ancestor_id.expect("shared");
    intake::flag_conflicts(&mut tx, fam.household_id, &[ancestor]).await?;
    let open = "select count(*) from review_item where kind = 'family_conflict' and status = 'open'";
    assert_eq!(count(&mut tx, open).await?, 2);

    // deciding on Lucía's profile closes Alex's
    let (decided, other) = if asked[0].1 == Some(lucia) {
        (asked[0].0, asked[1].0)
    } else {
        (asked[1].0, asked[0].0)
    };
    let item = review::get_item(&mut tx, decided).await?.expect("conflict");
    let preview = intake::preview_conflict(&mut tx, &item, user).await?;
    let offered = preview["conflicts"][0]["values"][1].clone();
    review::accept(
        &mut tx,
        decided,
        user,
        Some(&json!({"digest_seen": preview["digest"], "choices": {"death": {"value": offered}}})),
    )
    .await?;
    let (status, reason): (String, Option<String>) =
        sqlx::query_as("select status, decision_reason from review_item where id = $1")
            .bind(other)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(
        (status.as_str(), reason.as_deref()),
        ("rejected", Some(intake::DECIDED_ELSEWHERE))
    );
    Ok(())
}

/// A person who settles a conflict in the family editor closes the item that asked about it; the
/// item stays open while another field still needs a decision (#328 review round 15).
#[tokio::test]
async fn a_correction_that_settles_a_conflict_closes_its_item() -> R {
    let mut wrong = Vec::new();
    for settles_all in [true, false] {
        let env = Env::new().await?;
        let mut tx = env.tx().await?;
        let fam = own_family(&mut tx).await?;
        let (alex, user) = (fam.profile("alex"), fam.user("alex"));
        let first = Rel {
            notes: Some("Synthetic note A"),
            ..TOMAS
        };
        upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[first]).await?;
        let mut docs = Vec::new();
        for (slug, patient, died, notes) in [
            ("lucia", "synthetic-lucia", "1950", "Synthetic note B"),
            ("alex", "synthetic-alex-b", "1949", "Synthetic note C"),
        ] {
            let rel = Rel {
                died,
                notes: Some(notes),
                ..TOMAS
            };
            let (doc, _) = upload(&mut tx, &env, &fam, slug, Some(patient), &[rel]).await?;
            let item = one_item(&mut tx, doc, intake::LINK).await?;
            approve(
                &mut tx,
                &item,
                user,
                json!({"choices": {"death": "take", "notes": "take"}}),
            )
            .await?;
            docs.push(doc);
        }
        // the file that decided leaves: death and notes disagree and nobody chose
        retract_document_facts_as_system(&mut tx, docs[1], "synthetic withdrawal").await?;
        let id: Uuid = sqlx::query_scalar(
            "select id from review_item where kind = 'family_conflict' and status = 'open' and profile_id = $1",
        )
        .bind(alex)
        .fetch_one(&mut *tx)
        .await?;
        let item = review::get_item(&mut tx, id).await?.expect("conflict");
        let preview = intake::preview_conflict(&mut tx, &item, user).await?;
        let mut fields: Vec<&str> = preview["conflicts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["field"].as_str())
            .collect();
        fields.sort_unstable();
        assert_eq!(
            fields,
            ["death", "notes"],
            "positive control: two fields disagree: {preview}"
        );

        // the editor settles the death date (and, in one case, the notes) in the family editor with a
        // value no file offers; saving the value already shown authors nothing and settles nothing
        let current = the_shared(&mut tx, alex).await?;
        let mut edit = family::MemberIn::new(alex, "GGRFTH");
        edit.display_name = current.display_name.clone();
        edit.deceased = true;
        edit.death_date = Some("1948".into());
        edit.notes = current.notes.clone();
        if settles_all {
            edit.notes = Some("Synthetic note D".into());
        }
        ancestors::correct(&mut tx, &current, &edit, user).await?;
        let (status, reason): (String, Option<String>) =
            sqlx::query_as("select status, decision_reason from review_item where id = $1")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        let want = if settles_all {
            ("rejected", Some(intake::SETTLED))
        } else {
            ("open", None)
        };
        if (status.as_str(), reason.as_deref()) != want {
            wrong.push(format!(
                "settles all {settles_all}: the item is {status} ({reason:?}), want {want:?}"
            ));
        }
        let open: Vec<Uuid> = sqlx::query_scalar(
            "select id from review_item where kind = 'family_conflict' and status = 'open' and profile_id = $1",
        )
        .bind(alex)
        .fetch_all(&mut *tx)
        .await?;
        let want_open = if settles_all { Vec::new() } else { vec![id] };
        if open != want_open {
            wrong.push(format!(
                "settles all {settles_all}: open conflict items {open:?}, want {want_open:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// An adoption's dropped parent links follow the pedigree's visibility (#328 review round 15): a
/// reviewer who may not see a relative at either end of a dropped link is not told of that link, in
/// the preview or the approval's answer, while the digest still covers the whole plan, so both
/// reviewers' previews approve the same plan. The owner sees the link in both.
#[tokio::test]
async fn an_adoption_lists_only_the_dropped_links_the_reviewer_sees() -> R {
    use ownhealth_core::access::set_grant;
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (alex, owner, sam) = (fam.profile("alex"), fam.user("alex"), fam.user("sam"));
    // Sam reads Alex's records as a caregiver: no read:sensitive
    set_grant(&mut tx, sam, alex, "caregiver", None, Some(owner), None).await?;
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    let endpoint = the_shared(&mut tx, alex).await?.id;
    let plain = Rel { tag: None, ..TOMAS };
    let (doc, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex-b"), &[plain]).await?;
    let adopt = one_item(&mut tx, doc, intake::ADOPT).await?;
    let local: Uuid = adopt.payload["member_id"]
        .as_str()
        .expect("the local relative")
        .parse()?;
    let src = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        ..SrcIn::manual(Some(owner))
    });
    // a sensitive grandfather between the endpoint and the local relative
    let mut hidden = family::MemberIn::new(alex, "PGRFTH");
    hidden.sensitivity = vec!["mental_health".into()];
    let middle = family::add(&mut tx, &hidden, &src, "person", None, None).await?.id;
    let edge = |from: Uuid, to: Uuid| family::EdgeIn {
        profile_id: alex,
        from_member_id: from,
        to_member_id: Some(to),
        relationship: "parent_of".into(),
    };
    family::add_edge(&mut tx, &edge(endpoint, middle), &src, "person", None).await?;
    let closing = family::add_edge(&mut tx, &edge(middle, local), &src, "person", None)
        .await?
        .id;
    let ids = |v: &Value| -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| e.get("id").and_then(Value::as_str).or_else(|| e.as_str()))
            .map(str::to_string)
            .collect()
    };
    let by_owner = intake::preview(&mut tx, &adopt, owner, None).await?;
    let by_sam = intake::preview(&mut tx, &adopt, sam, None).await?;
    assert!(
        by_sam["digest"].is_string(),
        "positive control: Sam previews the adoption: {by_sam}"
    );
    let mut wrong = Vec::new();
    if ids(&by_owner[intake::DROPPED_EDGES]) != [closing.to_string()] {
        wrong.push(format!("the owner's preview: {by_owner}"));
    }
    if !ids(&by_sam[intake::DROPPED_EDGES]).is_empty() {
        wrong.push(format!(
            "Sam's preview names a link to a relative Sam may not see: {by_sam}"
        ));
    }
    if by_owner["digest"] != by_sam["digest"] {
        wrong.push("the digest does not cover the whole plan".into());
    }
    approve(&mut tx, &adopt, owner, json!({})).await?;
    let kept = review::get_item(&mut tx, adopt.id).await?.expect("the item");
    if ids(&intake::dropped_shown(&mut tx, &kept, owner).await?) != [closing.to_string()] {
        wrong.push("the owner's approval answer lost the link".into());
    }
    if !ids(&intake::dropped_shown(&mut tx, &kept, sam).await?).is_empty() {
        wrong.push("an approval answer names a link to a relative its reader may not see".into());
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// Keeping a relative from a file on the profile checks it under the importer's rules, as an ordinary
/// held FHIR relative is (#328 review round 15): a new version of a bound stream whose age at death
/// the years since its birth rule out, which the import keeps under 1.0.4's checks, is kept on the
/// profile with that age.
#[tokio::test]
async fn keeping_a_relative_on_the_profile_checks_it_as_the_import_did() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));
    let v1 = Rel {
        version: Some("1"),
        ..TOMAS
    };
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[v1]).await?;
    let v2 = Rel {
        version: Some("2"),
        ..TOMAS
    };
    let mut file = bundle(&mut tx, &fam, "alex", Some("synthetic-alex"), &[v2]).await?;
    let relative = &mut file["entry"][1]["resource"];
    relative
        .as_object_mut()
        .expect("an object")
        .shift_remove("deceasedDate");
    relative["bornDate"] = json!("2000");
    relative["deceasedAge"] = json!({"value": 80, "unit": "a", "system": "http://unitsofmeasure.org", "code": "a"});
    let (doc, _) = upload_file(&mut tx, &env, &fam, "alex", file).await?;
    let item = one_item(&mut tx, doc, intake::CHANGE).await?;
    assert_eq!(
        item.payload[intake::FILE_RULES]["queued_before_dates"],
        json!(true),
        "the item keeps the importer's rule: {}",
        item.payload
    );
    let keep = intake::preview(&mut tx, &item, user, None).await?["keep_digest"].clone();
    review::accept(
        &mut tx,
        item.id,
        user,
        Some(&json!({"keep_local": true, "digest_seen": keep})),
    )
    .await?;
    let kept: Vec<Member> = family::list(&mut tx, alex, true)
        .await?
        .into_iter()
        .filter(|m| m.ancestor_id.is_none())
        .collect();
    let [kept] = kept.as_slice() else {
        anyhow::bail!("expected one relative kept on the profile, got {kept:?}");
    };
    assert_eq!((kept.born_year, kept.death_age), (Some(2000), Some(80)));
    // the rule is the importer's only: a relative a person types with the same ages is refused
    let mut typed = family::MemberIn::new(alex, "GGRFTH");
    typed.deceased = true;
    typed.born_year = Some(2000);
    typed.death_age = Some(80);
    assert!(
        typed.normalized().is_err(),
        "a typed relative keeps the full date check"
    );
    Ok(())
}

/// A tagged relative with a failed import check never reaches shared history without a person (#328
/// review round 15): a relative who died at 70 with a condition that began at 80 loses that age at
/// onset and the check fails. With no shared relative of its tag, it waits in review on the local
/// path with the check; with one whose facts it matches, it waits as a link item that names the
/// check, instead of publishing. A relative whose checks pass publishes (the control).
#[tokio::test]
async fn a_tagged_relative_with_a_failed_check_waits_for_review() -> R {
    let onset = |file: &mut Value, age: i64| {
        let relative = &mut file["entry"][1]["resource"];
        relative["bornDate"] = json!("1881");
        relative["condition"] = json!([{"code": {"text": "Synthetic condition"},
            "onsetAge": {"value": age, "unit": "a", "system": "http://unitsofmeasure.org", "code": "a"}}]);
    };
    let failed = |payload: &Value| {
        payload["checks"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|c| c["name"] == json!("conditions.onset_age") && c["ok"] == json!(false))
    };
    let mut wrong = Vec::new();
    for (known, age) in [(false, 80), (true, 80), (false, 60)] {
        let env = Env::new().await?;
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        if known {
            // a valid file makes the shared relative: the same condition, with no age at onset
            let mut first = bundle(&mut tx, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
            onset(&mut first, 0);
            first["entry"][1]["resource"]["condition"][0]
                .as_object_mut()
                .expect("an object")
                .shift_remove("onsetAge");
            let (_, summary) = upload_file(&mut tx, &env, &fam, "alex", first).await?;
            assert_eq!(summary.accepted, 1, "positive control: {summary:?}");
        }
        let ancestors_before = count(&mut tx, "select count(*) from family_ancestor").await?;
        let mut file = bundle(&mut tx, &fam, "alex", Some("synthetic-alex-b"), &[TOMAS]).await?;
        onset(&mut file, age);
        let (doc, summary) = upload_file(&mut tx, &env, &fam, "alex", file).await?;
        let ancestors_after = count(&mut tx, "select count(*) from family_ancestor").await?;
        // every open item of the file, family or not: an unknown tag holds the relative as fhir_unmapped
        let items = review::list_items(
            &mut tx,
            &ItemQuery {
                document_id: Some(doc),
                status: Some("open".into()),
                ..ItemQuery::default()
            },
        )
        .await?;
        let case = format!("known tag {known}, onset {age}");
        if age == 60 {
            if (summary.accepted, summary.queued) != (1, 0) {
                wrong.push(format!(
                    "{case}: the valid relative did not publish: {summary:?} {items:?}"
                ));
            }
            continue;
        }
        if (summary.accepted, summary.queued) != (0, 1) {
            wrong.push(format!("{case}: published without review: {summary:?}"));
        }
        if ancestors_after != ancestors_before {
            wrong.push(format!("{case}: a shared relative was made"));
        }
        let want = if known { intake::LINK } else { "fhir_unmapped" };
        match items.as_slice() {
            [item] if item.kind == want && failed(&item.payload) => {}
            other => wrong.push(format!(
                "{case}: want one {want} item with the failed check, got {other:?}"
            )),
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// Round 5 of the #305 review, finding 1: a conflict item opens only while its own profile shows the
/// relative. After Alex unlinks Tomás, the item asked on Alex's profile neither opens, previews nor
/// accepts for a reader who still sees him through Lucía's, and it closes; Lucía's item stays.
#[tokio::test]
async fn a_conflict_item_closes_when_its_profile_stops_showing_the_relative() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (alex, lucia, user) = (fam.profile("alex"), fam.profile("lucia"), fam.user("alex"));
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    let mut docs = Vec::new();
    for (slug, patient, died) in [
        ("lucia", "synthetic-lucia", "1950"),
        ("alex", "synthetic-alex-b", "1949"),
    ] {
        let (doc, _) = upload(&mut tx, &env, &fam, slug, Some(patient), &[Rel { died, ..TOMAS }]).await?;
        let item = one_item(&mut tx, doc, intake::LINK).await?;
        approve(&mut tx, &item, user, json!({"choices": {"death": "take"}})).await?;
        docs.push(doc);
    }
    retract_document_facts_as_system(&mut tx, docs[1], "synthetic withdrawal").await?;
    let item_on = async |tx: &mut PgConnection, profile: Uuid| -> anyhow::Result<ReviewItem> {
        let id: Uuid = sqlx::query_scalar(
            "select id from review_item where kind = 'family_conflict' and status = 'open' and profile_id = $1",
        )
        .bind(profile)
        .fetch_one(&mut *tx)
        .await?;
        Ok(review::get_item(&mut *tx, id).await?.expect("conflict"))
    };
    let on_alex = item_on(&mut tx, alex).await?;
    let on_lucia = item_on(&mut tx, lucia).await?;
    let principal = Principal::session(user, fam.household_id);
    let alex_perm = effective_permission(&mut tx, &principal, alex).await?;
    let lucia_perm = effective_permission(&mut tx, &principal, lucia).await?;
    assert!(
        intake::item_opens(&mut tx, &on_alex, &alex_perm).await?,
        "positive control: Alex's item opens while Alex shows Tomás"
    );

    let endpoint = the_shared(&mut tx, alex).await?.id;
    family::retract(&mut tx, endpoint, "unlinked in a synthetic test").await?;
    assert!(
        !intake::item_opens(&mut tx, &on_alex, &alex_perm).await?,
        "Alex no longer shows Tomás, so the item asked there does not open"
    );
    let preview = intake::preview_conflict(&mut tx, &on_alex, user).await?;
    assert_eq!(preview, json!({"unavailable": true}));
    let mut sp = sqlx::Connection::begin(&mut *tx).await?;
    let refused = intake::accept_conflict(&mut sp, &on_alex, user, Some(&json!({"digest_seen": Uuid::nil()}))).await;
    sp.rollback().await?;
    assert!(matches!(refused, Err(Error::Review(_))), "{refused:?}");
    let (status, reason): (String, Option<String>) =
        sqlx::query_as("select status, decision_reason from review_item where id = $1")
            .bind(on_alex.id)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(
        (status.as_str(), reason.as_deref()),
        ("rejected", Some(intake::NO_LONGER_SHOWN))
    );
    assert!(
        intake::item_opens(&mut tx, &on_lucia, &lucia_perm).await?,
        "Lucía still shows Tomás: her item stays"
    );
    Ok(())
}

/// Finding 16 of the #305 review: a value typed in review holds up as a person's correction of
/// the shared relative would. A death typed before the authored birth is refused, as the family
/// editor refuses it; a death after it is kept.
#[tokio::test]
async fn a_typed_value_passes_the_editors_date_rules() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));
    let v1 = Rel {
        version: Some("1"),
        ..TOMAS
    };
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[v1]).await?;
    let current = the_shared(&mut tx, alex).await?;
    let mut edit = family::MemberIn::new(alex, "GGRFTH");
    edit.display_name = current.display_name.clone();
    edit.deceased = true;
    edit.born_date = Some("1900".into());
    edit.death_date = Some("1951".into());
    ancestors::correct(&mut tx, &current, &edit, user).await?;
    let v2 = Rel {
        version: Some("2"),
        died: "1952",
        ..TOMAS
    };
    let (d2, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[v2]).await?;
    let item = one_item(&mut tx, d2, intake::CHANGE).await?;
    let digest = intake::preview(&mut tx, &item, user, None).await?["digest"].clone();
    let typed = |date: &str| json!({"digest_seen": digest, "choices": {"death": {"value": {"date": date}}}});

    let refused = try_accept(&mut tx, item.id, user, typed("1890")).await?;
    assert!(matches!(refused, Some(Error::Invalid(_))), "{refused:?}");
    review::accept(&mut tx, item.id, user, Some(&typed("1950"))).await?;
    let row = the_shared(&mut tx, alex).await?;
    assert_eq!(
        (row.born_date.as_deref(), row.death_date.as_deref()),
        (Some("1900"), Some("1950"))
    );
    Ok(())
}

/// Finding 5 of the #305 review: accepting an "adopt?" suggestion that would change a shared
/// relative needs one of its editors, as any change does. The editor's acceptance still adopts.
#[tokio::test]
async fn adopting_into_a_shared_relative_needs_its_editor() -> R {
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (lucia, alex, sam) = (fam.profile("lucia"), fam.user("alex"), fam.user("sam"));
    // Sam types the relative in on Lucía's profile, so Sam is its editor; Alex, another guardian
    // of Lucía, sees it and is not
    let mut typed = family::MemberIn::new(lucia, "GGRFTH");
    typed.display_name = Some("Tomás Ortega".into());
    typed.deceased = true;
    typed.death_date = Some("1951".into());
    let src = SrcRef::New(SrcIn {
        profile_id: Some(lucia),
        ..SrcIn::new("manual")
    });
    ancestors::create(&mut tx, &typed, &src, "person", Some(sam)).await?;
    let ancestor = the_shared(&mut tx, lucia).await?.ancestor_id;
    assert!(!ancestors::can_edit(&mut tx, ancestor.expect("shared"), alex).await?);

    // an untagged file with a note only it has: a local relative and an "adopt?" suggestion
    let noted = Rel {
        tag: None,
        notes: Some("a note only this file has"),
        ..TOMAS
    };
    let (doc, _) = upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia"), &[noted]).await?;
    let adopt = one_item(&mut tx, doc, intake::ADOPT).await?;
    let digest = intake::preview(&mut tx, &adopt, alex, None).await?["digest"].clone();
    let refused = try_accept(&mut tx, adopt.id, alex, json!({"digest_seen": digest})).await?;
    assert!(matches!(refused, Some(Error::AccessDenied { .. })), "{refused:?}");
    assert_eq!(
        the_shared(&mut tx, lucia).await?.notes,
        None,
        "nothing changed for the other profiles"
    );

    approve(&mut tx, &adopt, sam, json!({})).await?;
    let row = the_shared(&mut tx, lucia).await?;
    assert_eq!(
        (row.ancestor_id, row.notes.as_deref()),
        (ancestor, Some("a note only this file has"))
    );
    Ok(())
}

/// Finding 11 of the #305 review: a file moved with no re-import (a SMART Health Card) before
/// anyone decided on its queued shared relative asks again on the new profile. A file whose
/// untagged relative the profile shared asks the new profile too, instead of dropping it.
#[tokio::test]
async fn a_moved_file_asks_again_about_its_shared_relatives() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (alex, sam, user) = (fam.profile("alex"), fam.profile("sam"), fam.user("alex"));
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;

    // queued on Lucía and never decided
    let differs = Rel { died: "1950", ..TOMAS };
    let (queued, _) = upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia"), &[differs]).await?;
    one_item(&mut tx, queued, intake::LINK).await?;
    move_file(&mut tx, queued, sam).await?;
    assert_eq!(asked_on(&mut tx, queued, sam).await?, [intake::LINK]);

    // an untagged relative Alex adopted into the shared relative
    let plain = Rel { tag: None, ..TOMAS };
    let (adopted, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex-b"), &[plain]).await?;
    let adopt = one_item(&mut tx, adopted, intake::ADOPT).await?;
    approve(&mut tx, &adopt, user, json!({})).await?;
    assert_eq!(shared_rows(&mut tx, alex).await?.len(), 1);
    move_file(&mut tx, adopted, sam).await?;
    assert_eq!(asked_on(&mut tx, adopted, sam).await?, [intake::LINK]);
    Ok(())
}

/// An adoption carries the local relative's own links to the shared relative, as a promotion does:
/// its parent edges point at the endpoint, and the profile documents attached to it stay attached
/// (#305 review round 6). An endpoint that already holds the same document keeps one link.
#[tokio::test]
async fn an_adoption_keeps_the_local_relatives_edges_and_documents() -> R {
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));
    let (tagged, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    let endpoint = the_shared(&mut tx, alex).await?.id;
    let plain = Rel { tag: None, ..TOMAS };
    let (doc, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex-b"), &[plain]).await?;
    let adopt = one_item(&mut tx, doc, intake::ADOPT).await?;
    let local: Uuid = adopt.payload["member_id"]
        .as_str()
        .expect("the local relative")
        .parse()?;
    let src = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        ..SrcIn::manual(Some(user))
    });
    // the local relative is the parent of a grandfather Alex typed, and has two profile documents,
    // one of them already on the endpoint
    let grandfather = family::add(
        &mut tx,
        &family::MemberIn::new(alex, "PGRFTH"),
        &src,
        "person",
        None,
        None,
    )
    .await?
    .id;
    let edge = family::EdgeIn {
        profile_id: alex,
        from_member_id: local,
        to_member_id: Some(grandfather),
        relationship: "parent_of".into(),
    };
    family::add_edge(&mut tx, &edge, &src, "person", None).await?;
    family::change_documents(&mut tx, local, &[doc, tagged], &[], true).await?;
    family::change_documents(&mut tx, endpoint, &[tagged], &[], true).await?;
    approve(&mut tx, &adopt, user, json!({})).await?;
    assert_eq!(
        the_shared(&mut tx, alex).await?.id,
        endpoint,
        "positive control: the same endpoint"
    );
    let edges: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "select from_member_id, to_member_id from family_edge where profile_id = $1 and status = 'current'",
    )
    .bind(alex)
    .fetch_all(&mut *tx)
    .await?;
    assert_eq!(
        edges,
        [(endpoint, Some(grandfather))],
        "the parent edge stays on the local row"
    );
    let mut docs: Vec<Uuid> =
        sqlx::query_scalar("select document_id from family_member_document where family_member_id = $1")
            .bind(endpoint)
            .fetch_all(&mut *tx)
            .await?;
    docs.sort();
    let mut want = vec![doc, tagged];
    want.sort();
    assert_eq!(docs, want, "the local row's documents stay behind");
    Ok(())
}

/// An adoption keeps the pedigree acyclic (#328 review round 4). Two shapes close a cycle when the
/// local relative's edges move to the shared endpoint: the endpoint is the parent of X and X the
/// parent of the local relative, or the local relative is the parent of Y and Y the parent of the
/// endpoint. In each, the endpoint's own edge stays and the moved edge is dropped, superseded with a
/// reason that says it would close a cycle; an edge that closes nothing still moves.
#[tokio::test]
async fn an_adoption_never_closes_a_cycle_in_the_pedigree() -> R {
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let env = Env::new().await?;
    // each shape whose adoption closed a cycle, lost an edge or left no reason
    let mut broken = Vec::new();
    for endpoint_is_parent in [true, false] {
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        let (alex, user) = (fam.profile("alex"), fam.user("alex"));
        upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
        let endpoint = the_shared(&mut tx, alex).await?.id;
        let plain = Rel { tag: None, ..TOMAS };
        let (doc, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex-b"), &[plain]).await?;
        let adopt = one_item(&mut tx, doc, intake::ADOPT).await?;
        let local: Uuid = adopt.payload["member_id"]
            .as_str()
            .expect("the local relative")
            .parse()?;
        let src = SrcRef::New(SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(Some(user))
        });
        let typed = |code: &str| family::MemberIn::new(alex, code);
        let middle = family::add(&mut tx, &typed("PGRFTH"), &src, "person", None, None)
            .await?
            .id;
        // a relative that closes nothing: its edge moves in both shapes
        let other = family::add(&mut tx, &typed("PGRMTH"), &src, "person", None, None)
            .await?
            .id;
        let edge = |from: Uuid, to: Uuid| family::EdgeIn {
            profile_id: alex,
            from_member_id: from,
            to_member_id: Some(to),
            relationship: "parent_of".into(),
        };
        // the edge the endpoint keeps, and the local edge that would close the cycle
        let (kept, moved) = if endpoint_is_parent {
            ((endpoint, middle), (middle, local))
        } else {
            ((middle, endpoint), (local, middle))
        };
        family::add_edge(&mut tx, &edge(kept.0, kept.1), &src, "person", None).await?;
        family::add_edge(&mut tx, &edge(moved.0, moved.1), &src, "person", None).await?;
        family::add_edge(&mut tx, &edge(local, other), &src, "person", None).await?;
        approve(&mut tx, &adopt, user, json!({})).await?;

        let mut edges: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(
            "select from_member_id, to_member_id from family_edge where profile_id = $1 and status = 'current'",
        )
        .bind(alex)
        .fetch_all(&mut *tx)
        .await?;
        edges.sort();
        let mut want = vec![(kept.0, Some(kept.1)), (endpoint, Some(other))];
        want.sort();
        if edges != want {
            broken.push(format!("endpoint is parent: {endpoint_is_parent}: edges {edges:?}"));
            continue;
        }
        let reason: Option<String> = sqlx::query_scalar(
            "select status_reason from family_edge where profile_id = $1 and from_member_id = $2 \
             and to_member_id = $3 and status = 'superseded'",
        )
        .bind(alex)
        .bind(moved.0)
        .bind(moved.1)
        .fetch_one(&mut *tx)
        .await?;
        if reason.as_deref() != Some("shared: would close a cycle") {
            broken.push(format!("endpoint is parent: {endpoint_is_parent}: reason {reason:?}"));
        }
    }
    assert!(
        broken.is_empty(),
        "an adoption closed a cycle in the pedigree: {broken:#?}"
    );
    Ok(())
}

/// Finding 5 of the #305 review: a shared relative nobody holds any more takes no change from
/// someone who is not its editor. Another profile's file that would change it waits; only a
/// restoration of the same version from the same profile needs no editor.
#[tokio::test]
async fn a_dormant_relative_takes_no_change_from_a_non_editor() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (sam, alex) = (fam.profile("sam"), fam.user("alex"));
    let (first, _) = upload(&mut tx, &env, &fam, "sam", Some("synthetic-sam"), &[TOMAS]).await?;
    let ancestor = the_shared(&mut tx, sam).await?.ancestor_id.expect("shared");
    retract_document_facts_as_system(&mut tx, first, "synthetic withdrawal").await?;
    assert!(shared_rows(&mut tx, sam).await?.is_empty(), "nobody holds the relative");
    assert!(!ancestors::can_edit(&mut tx, ancestor, alex).await?);

    let noted = Rel {
        notes: Some("Another file's note"),
        ..TOMAS
    };
    let (doc, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[noted]).await?;
    let item = one_item(&mut tx, doc, intake::LINK).await?;
    let digest = intake::preview(&mut tx, &item, alex, None).await?["digest"].clone();
    assert!(digest.is_string(), "the relative shows to Alex");
    let refused = try_accept(&mut tx, item.id, alex, json!({"digest_seen": digest})).await?;
    assert!(matches!(refused, Some(Error::AccessDenied { .. })), "{refused:?}");
    Ok(())
}

/// A note keeps a relative's handle only while the relative is available: once its last file leaves,
/// an existing note drops the handle and a new note cannot reference it, the same as a missing id
/// (#305 review round 2, finding 9).
#[tokio::test]
async fn a_note_drops_a_relative_whose_last_file_left() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::notes::{NoteIn, add_note, get_note};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    let (doc, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    let relative = the_shared(&mut tx, alex).await?.id;
    let perm = effective_permission(&mut tx, &Principal::session(fam.user("alex"), fam.household_id), alex).await?;
    let note = |relative_ids: Vec<Uuid>| NoteIn {
        profile_id: alex,
        kind: "note".into(),
        title: None,
        body: "A synthetic note about a relative".into(),
        author_kind: "person".into(),
        author_id: None,
        lang: None,
        attach_to: None,
        visit_id: None,
        appointment_id: None,
        relative_ids,
        effective_at: None,
        sensitivity: Vec::new(),
        quotes: Vec::new(),
        sources: Vec::new(),
    };
    let src = SrcRef::New(SrcIn::manual(Some(fam.user("alex"))));
    let written = add_note(
        &mut tx,
        &env.blobs,
        &perm,
        &OpensEverySource,
        &note(vec![relative]),
        &src,
        None,
        false,
    )
    .await?;
    assert_eq!(written.note.relative_ids, [relative]);

    retract_document_facts_as_system(&mut tx, doc, "synthetic withdrawal").await?;
    let read = get_note(&mut tx, &perm, &OpensEverySource, written.note.id, false)
        .await?
        .expect("the note");
    assert!(read.note.relative_ids.is_empty(), "{:?}", read.note.relative_ids);
    let missing = add_note(
        &mut tx,
        &env.blobs,
        &perm,
        &OpensEverySource,
        &note(vec![Uuid::new_v4()]),
        &src,
        None,
        false,
    )
    .await;
    let dormant = add_note(
        &mut tx,
        &env.blobs,
        &perm,
        &OpensEverySource,
        &note(vec![relative]),
        &src,
        None,
        false,
    )
    .await;
    assert!(matches!(missing, Err(Error::NotFound(_))), "{missing:?}");
    assert_eq!(
        dormant.as_ref().map_err(ToString::to_string).err(),
        missing.as_ref().map_err(ToString::to_string).err(),
        "a dormant relative answers as a missing one"
    );
    Ok(())
}

/// Alex's own grant on Carmen's profile: a caregiver's, with read:records and no read:sensitive.
async fn caregiver(conn: &mut PgConnection, fam: &Family) -> anyhow::Result<ownhealth_core::access::Permission> {
    use ownhealth_core::access::{Principal, effective_permission};
    Ok(effective_permission(
        conn,
        &Principal::session(fam.user("alex"), fam.household_id),
        fam.profile("carmen"),
    )
    .await?)
}

/// A file of `slug`'s that a sensitive diagnosis next to the relatives makes sensitive: the
/// relatives carry no tag of their own.
async fn sensitive_upload(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    slug: &str,
    patient: &str,
    rels: &[Rel<'_>],
) -> anyhow::Result<(Uuid, ImportSummary)> {
    let mut file = bundle(conn, fam, slug, Some(patient), rels).await?;
    file["id"] = json!(Uuid::new_v4().to_string());
    if let Some(entries) = file["entry"].as_array_mut() {
        entries.push(json!({"fullUrl": format!("{BASE}/Condition/c1"), "resource": {
            "resourceType": "Condition", "id": "c1",
            "meta": {"security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "HIV"}]},
            "clinicalStatus": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-clinical", "code": "active"}]},
            "code": {"coding": [{"system": "http://snomed.info/sct", "code": "86406008"}]},
            "subject": {"reference": "Patient/subject"}}}));
    }
    let data = serde_json::to_vec(&file)?;
    let doc = store_doc(conn, &env.blobs, fam, slug, &data, "relatives.json", JSON).await?;
    let summary = import_fhir(conn, &env.blobs, doc).await?;
    Ok((doc, summary))
}

/// A family list reads each shared relative's link and sensitivity in one snapshot with its facts
/// (#305 review round 4): when the profile's only, sensitive file leaves between the statement that
/// chose the links and the resolver's read, the relative never shows to a reader without sensitive
/// access with the other profile's ordinary facts; the link went dormant, so it does not show.
#[tokio::test]
async fn a_list_never_pairs_a_link_it_chose_with_facts_read_after_its_file_left() -> R {
    use ownhealth_core::testing::{arm, disarm, reached};
    const POINT: &str = "family.list.selected";
    let env = Env::new().await?;
    let pool = env.db.pool.clone();
    let mut c = pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));
    // Alex's only file of Tomás is sensitive; Lucía's file of him is not
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (secret, _) = sensitive_upload(&mut tx, &env, &fam, "alex", "synthetic-alex", &[TOMAS]).await?;
    tx.commit().await?;
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (plain, _) = upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia"), &[TOMAS]).await?;
    tx.commit().await?;
    let link = one_item(&mut c, plain, intake::LINK).await?;
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    approve(&mut tx, &link, user, json!({})).await?;
    tx.commit().await?;
    assert_eq!(
        family::list(&mut c, alex, true).await?.len(),
        1,
        "positive control: Alex holds him"
    );
    assert!(
        family::list(&mut c, alex, false).await?.is_empty(),
        "positive control: hidden without sensitive access"
    );

    let point = arm(POINT, alex);
    let mut reader = pool.acquire().await?;
    let mut read = tokio::spawn(async move { family::list(&mut reader, alex, false).await });
    reached(POINT, alex, &point, &mut read, std::time::Duration::from_secs(60)).await?;
    disarm(POINT, alex);
    // between the statement that chose the links and the resolver, Alex's file leaves
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    retract_document_facts_as_system(&mut tx, secret, "synthetic withdrawal").await?;
    tx.commit().await?;
    point.resume.notify_one();
    let shown = read.await??;
    assert!(shown.is_empty(), "{shown:?}");
    // control: the link is dormant now, for every reader
    assert!(family::list(&mut c, alex, true).await?.is_empty());
    Ok(())
}

/// The relatives of `profile` as (ancestor, name) pairs, every one included.
async fn shown(conn: &mut PgConnection, profile: Uuid) -> anyhow::Result<Vec<(Option<Uuid>, Option<String>)>> {
    Ok(family::list(conn, profile, true)
        .await?
        .into_iter()
        .map(|m| (m.ancestor_id, m.display_name))
        .collect())
}

/// One commit that renames Alex's shared relative and links a second one to Alex, made while a
/// family list stands between its link statement and the resolver: the list shows the history
/// before or after that commit, never the old links with the new facts (#305 review round 5). An idle
/// connection reads in its own repeatable read snapshot and shows the state before; a read committed
/// transaction reads again and shows the state after.
#[tokio::test]
async fn a_list_shows_one_state_of_the_history_across_its_statements() -> R {
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_core::testing::{arm, disarm, reached};
    const POINT: &str = "family.list.selected";
    let env = Env::new().await?;
    let pool = env.db.pool.clone();
    let mut c = pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (alex, lucia, user) = (fam.profile("alex"), fam.profile("lucia"), fam.user("alex"));
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    tx.commit().await?;
    let tomas_ancestor = the_shared(&mut c, alex).await?.ancestor_id;
    let rosa = Rel {
        id: "rosa",
        tag: Some("rosa"),
        ..TOMAS
    };
    let pedro = Rel {
        id: "pedro",
        tag: Some("pedro"),
        ..TOMAS
    };
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia"), &[rosa, pedro]).await?;
    tx.commit().await?;
    for in_transaction in [false, true] {
        let before = shown(&mut c, alex).await?;
        assert_eq!(
            before.len(),
            1 + usize::from(in_transaction),
            "positive control: {before:?}"
        );
        let point = arm(POINT, alex);
        let mut reader = pool.acquire().await?;
        let mut read = tokio::spawn(async move {
            if in_transaction {
                let mut tx = sqlx::Connection::begin(&mut *reader).await?;
                let rows = family::list(&mut tx, alex, true).await?;
                tx.commit().await?;
                anyhow::Ok(rows)
            } else {
                Ok(family::list(&mut reader, alex, true).await?)
            }
        });
        reached(POINT, alex, &point, &mut read, std::time::Duration::from_secs(60)).await?;
        disarm(POINT, alex);
        let mut tx = sqlx::Connection::begin(&mut *c).await?;
        let current = family::list(&mut tx, alex, true).await?;
        let tomas = current
            .iter()
            .find(|m| m.ancestor_id == tomas_ancestor)
            .expect("Tomás")
            .clone();
        let mut renamed = family::shared_member_in(&tomas);
        renamed.display_name = Some(format!("Tomás Ortega {}", u8::from(in_transaction) + 2));
        ancestors::correct(&mut tx, &tomas, &renamed, user).await?;
        // and one of Lucía's relatives Alex does not show yet comes to Alex
        let on_lucia = shared_rows(&mut tx, lucia)
            .await?
            .into_iter()
            .find(|m| !current.iter().any(|a| a.ancestor_id == m.ancestor_id))
            .expect("a relative of Lucía's only");
        let src = SrcRef::New(SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(Some(user))
        });
        ancestors::link_descendant(&mut tx, &on_lucia, alex, "GGRFTH", false, user, &src).await?;
        tx.commit().await?;
        point.resume.notify_one();
        let rows: Vec<_> = read
            .await??
            .into_iter()
            .map(|m| (m.ancestor_id, m.display_name))
            .collect();
        let after = shown(&mut c, alex).await?;
        assert_ne!(before, after, "positive control: the commit changed the list");
        let expected = if in_transaction { &after } else { &before };
        assert_eq!(&rows, expected, "a torn read (in a transaction: {in_transaction})");
    }
    Ok(())
}

/// An endpoint the profile unlinked answers as an unknown relative to a lookup, never as an older
/// version of a known one: an MCP correction of it gets "unknown record", not "stale version" (#305
/// review round 2, finding 8).
#[tokio::test]
async fn an_unlinked_endpoint_answers_as_an_unknown_relative() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let carmen = fam.profile("carmen");
    upload(&mut tx, &env, &fam, "carmen", Some("synthetic-carmen"), &[TOMAS]).await?;
    let endpoint = the_shared(&mut tx, carmen).await?.id;
    let perm = caregiver(&mut tx, &fam).await?;
    let before = family::gate::relative(&mut tx, &perm, endpoint, family::Cutoff::Now).await?;
    assert!(before.is_some(), "positive control: the linked relative shows");
    family::retract(&mut tx, endpoint, "unlinked in a synthetic test").await?;
    let unlinked = family::gate::relative(&mut tx, &perm, endpoint, family::Cutoff::Now).await?;
    let unknown = family::gate::relative(&mut tx, &perm, Uuid::new_v4(), family::Cutoff::Now).await?;
    assert_eq!(
        unlinked.map(|m| m.id),
        unknown.map(|m| m.id),
        "an unlinked endpoint shows as a missing one"
    );
    Ok(())
}

/// An as-of read takes the link's visibility and the ancestor's present sensitivity from one snapshot:
/// a sensitive file whose approval brings a dormant link back between the resolver's read and the
/// link check never lets an ordinary reader see the captured facts (#305 review round 2, finding 10).
#[tokio::test]
async fn a_link_that_comes_back_sensitive_mid_read_stays_hidden() -> R {
    use ownhealth_core::access::{Principal, effective_permission, set_grant};
    let env = Env::new().await?;
    let pool = env.db.pool.clone();
    let mut c = pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (alex, owner) = (fam.profile("alex"), fam.user("alex"));
    // Sam reads Alex's records as a caregiver: no read:sensitive
    set_grant(&mut c, fam.user("sam"), alex, "caregiver", None, Some(owner), None).await?;
    let reader = effective_permission(&mut c, &Principal::session(fam.user("sam"), fam.household_id), alex).await?;
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (first, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    tx.commit().await?;
    let endpoint = the_shared(&mut c, alex).await?.id;
    let captured = shared::capture(&mut c, fam.household_id).await?;
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    retract_document_facts_as_system(&mut tx, first, "synthetic withdrawal").await?;
    tx.commit().await?;
    // the same relative again, in a file another entry makes sensitive: it waits for review
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (second, _) = sensitive_upload(&mut tx, &env, &fam, "alex", "synthetic-alex", &[TOMAS]).await?;
    tx.commit().await?;
    let queued: Vec<ReviewItem> = open_items(&mut c, second)
        .await?
        .into_iter()
        .filter(|i| intake::is_family_kind(&i.kind))
        .collect();
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert!(
        shared_rows(&mut c, alex).await?.is_empty(),
        "the link is dormant before the read"
    );

    let pause = ownhealth_core::testing::arm("family.hydrate.resolved", endpoint);
    let mut conn = pool.acquire().await?;
    let mut read = tokio::spawn(async move {
        family::gate::relative(&mut conn, &reader, endpoint, family::Cutoff::History(captured)).await
    });
    let limit = std::time::Duration::from_secs(60);
    ownhealth_core::testing::reached("family.hydrate.resolved", endpoint, &pause, &mut read, limit).await?;
    // between the resolver's read and the link check, the owner approves the sensitive file
    let mut tx = pool.begin().await?;
    approve(&mut tx, &queued[0], owner, json!({})).await?;
    tx.commit().await?;
    pause.resume.notify_one();
    let shown = read.await??;
    ownhealth_core::testing::disarm("family.hydrate.resolved", endpoint);
    assert_eq!(
        shared::endpoint_access(&mut c, endpoint).await?,
        (true, true),
        "positive control: the link is back, and sensitive"
    );
    assert!(shown.is_none(), "{shown:?}");
    Ok(())
}

/// A file another entry makes sensitive changes who may read the shared relative on every profile
/// that links it, even when the relative's facts are the same: it never publishes by itself, a
/// non-editor cannot approve it, and an editor's approval makes the relative sensitive (#305 review
/// round 2, finding 12). The sensitive entry comes after the relative in the file, so the file's
/// sensitivity must be known before its relatives route.
#[tokio::test]
async fn a_file_that_makes_a_shared_relative_sensitive_needs_its_editor() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (lucia, alex, sam) = (fam.profile("lucia"), fam.user("alex"), fam.user("sam"));
    // Sam, a guardian of Lucía, reads Alex's records too, so every file behind the relative opens
    // to Sam: Sam sees the relative and is no editor of it
    ownhealth_core::access::set_grant(&mut tx, sam, fam.profile("alex"), "caregiver", None, Some(alex), None).await?;
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    let (linked, _) = upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia"), &[TOMAS]).await?;
    let link = one_item(&mut tx, linked, intake::LINK).await?;
    approve(&mut tx, &link, alex, json!({})).await?;
    let endpoint = the_shared(&mut tx, lucia).await?;
    let ancestor = endpoint.ancestor_id.expect("shared");
    assert!(!ancestors::can_edit(&mut tx, ancestor, sam).await?, "Sam is no editor");
    assert_eq!(shared::endpoint_access(&mut tx, endpoint.id).await?, (true, false));

    // the same version again on Lucía, in a file a sensitive diagnosis makes sensitive
    let (doc, summary) = sensitive_upload(&mut tx, &env, &fam, "lucia", "synthetic-lucia", &[TOMAS]).await?;
    assert_eq!(summary.queued, 1, "the relative waits for review: {summary:?}");
    assert_eq!(
        shared::endpoint_access(&mut tx, endpoint.id).await?,
        (true, false),
        "ordinary readers keep the relative until an editor decides"
    );
    let item = one_item(&mut tx, doc, intake::CHANGE).await?;
    let digest = intake::preview(&mut tx, &item, sam, None).await?["digest"].clone();
    let refused = try_accept(&mut tx, item.id, sam, json!({"digest_seen": digest})).await?;
    assert!(matches!(refused, Some(Error::AccessDenied { .. })), "{refused:?}");
    approve(&mut tx, &item, alex, json!({})).await?;
    assert_eq!(shared::endpoint_access(&mut tx, endpoint.id).await?, (true, true));
    Ok(())
}

/// An adoption follows the link approval's contract: it sends back the digest of the preview the
/// reviewer saw. A profile that unlinks the relative after that preview sends the approval back,
/// and only a fresh preview, which says it brings the relative back (`relinks`), can adopt it (#305
/// review round 2, finding 4).
#[tokio::test]
async fn an_adoption_never_brings_back_an_unlink_it_never_saw() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (lucia, alex) = (fam.profile("lucia"), fam.user("alex"));
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    let (linked, _) = upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia"), &[TOMAS]).await?;
    let link = one_item(&mut tx, linked, intake::LINK).await?;
    approve(&mut tx, &link, alex, json!({})).await?;
    let endpoint = the_shared(&mut tx, lucia).await?.id;

    // an untagged file of the same person on Lucía: a local relative and an "adopt?" suggestion
    let plain = Rel { tag: None, ..TOMAS };
    let (doc, _) = upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia-b"), &[plain]).await?;
    let adopt = one_item(&mut tx, doc, intake::ADOPT).await?;
    let seen = intake::preview(&mut tx, &adopt, alex, None).await?;
    assert_eq!(seen["relinks"], json!(false), "{seen}");

    // Lucía unlinks the relative after the preview
    family::retract(&mut tx, endpoint, "unlinked in a synthetic test").await?;
    let stale = try_accept(&mut tx, adopt.id, alex, json!({"digest_seen": seen["digest"]})).await?;
    assert!(
        matches!(&stale, Some(Error::Lifecycle(m)) if m == ancestors::SHARED_RELATIVE_CHANGED),
        "{stale:?}"
    );
    assert!(shared_rows(&mut tx, lucia).await?.is_empty(), "the unlink holds");
    let none = try_accept(&mut tx, adopt.id, alex, json!({})).await?;
    assert!(
        matches!(&none, Some(Error::Lifecycle(_))),
        "an adoption sends a digest: {none:?}"
    );

    // a fresh preview says the adoption brings the relative back; approving it is that decision
    let fresh = intake::preview(&mut tx, &adopt, alex, None).await?;
    assert_eq!(fresh["relinks"], json!(true), "{fresh}");
    approve(&mut tx, &adopt, alex, json!({})).await?;
    assert_eq!(shared_rows(&mut tx, lucia).await?.len(), 1);
    Ok(())
}

/// Store and import `file` on `slug`'s profile, as its own document.
async fn upload_file(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    slug: &str,
    mut file: Value,
) -> anyhow::Result<(Uuid, ImportSummary)> {
    file["id"] = json!(Uuid::new_v4().to_string());
    let data = serde_json::to_vec(&file)?;
    let doc = store_doc(conn, &env.blobs, fam, slug, &data, "relatives.json", JSON).await?;
    let summary = import_fhir(conn, &env.blobs, doc).await?;
    Ok((doc, summary))
}

/// A relative belongs to the Patient its own `patient.reference` names: in a bundle that holds the
/// profile's Patient and another person's, the other person's tagged relative never publishes on
/// the profile and waits for review, and a relative of the profile's Patient lives in that Patient's
/// stream even when another Patient comes first (#305 review round 2, finding 1).
#[tokio::test]
async fn a_relative_follows_its_own_patient_not_the_bundles() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    let file = bundle(&mut tx, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    let other = json!({"resource": {
        "resourceType": "Patient", "id": "other", "name": [{"text": "Bruno Synthetic"}],
        "birthDate": "1960-02-02", "identifier": [{"system": REGISTER, "value": "synthetic-other"}]}});
    // the other person's own great-grandfather, in a file with the profile's Patient first
    let bruno_side = Rel {
        id: "theirs",
        tag: Some("theirs"),
        ..TOMAS
    };
    let mut theirs = bundle(&mut tx, &fam, "alex", Some("synthetic-alex"), &[bruno_side]).await?;
    let entries = theirs["entry"].as_array_mut().expect("entries");
    entries.push(other.clone());
    entries[1]["resource"]["patient"]["reference"] = json!("Patient/other");

    // the other person's relative: held, nothing shared
    let (doc, summary) = upload_file(&mut tx, &env, &fam, "alex", theirs).await?;
    assert_eq!((summary.accepted, summary.queued), (0, 1), "{summary:?}");
    assert!(
        shared_rows(&mut tx, alex).await?.is_empty(),
        "another person's relative never shows"
    );
    assert_eq!(count(&mut tx, "select count(*) from family_publication").await?, 0);
    let held = review::list_items(
        &mut tx,
        &ItemQuery {
            document_id: Some(doc),
            status: Some("open".into()),
            ..ItemQuery::default()
        },
    )
    .await?;
    assert_eq!(
        held.iter().map(|i| i.kind.as_str()).collect::<Vec<_>>(),
        ["fhir_unmapped"]
    );

    // control: the profile's own relative in the same kind of file publishes
    let (own, plain) = upload_file(&mut tx, &env, &fam, "alex", file.clone()).await?;
    assert_eq!(plain.accepted, 1, "{plain:?}");
    let stream = "select patient from family_source_observation where document_id = $1";
    let expected: Option<String> = sqlx::query_scalar(stream).bind(own).fetch_one(&mut *tx).await?;

    // another Patient first, the Composition naming the profile's: the stream is the profile's
    let mut ordered = file.clone();
    let entries = ordered["entry"].as_array_mut().expect("entries");
    entries.insert(0, other.clone());
    entries.push(json!({"resource": {"resourceType": "Composition", "id": "c",
        "subject": {"reference": "Patient/subject"}, "status": "final", "title": "Synthetic summary"}}));
    let (doc, _) = upload_file(&mut tx, &env, &fam, "alex", ordered).await?;
    let got: Option<String> = sqlx::query_scalar(stream).bind(doc).fetch_one(&mut *tx).await?;
    assert_eq!(got, expected, "the stream follows the relative's own Patient");
    assert!(expected.is_some());
    Ok(())
}

/// A relative whose `patient.reference` names a Patient the file left out is held for review, even
/// when the file's only Patient is the profile's: the relative may be that other person's. A
/// relative that names the file's own Patient, as OwnHealth's export writes every relative, binds
/// to it (#305 review round 3, finding 3).
#[tokio::test]
async fn a_relative_of_a_patient_the_file_left_out_waits_for_review() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    let mut foreign = bundle(&mut tx, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    foreign["entry"][1]["resource"]["patient"]["reference"] = json!("Patient/bruno");

    let (doc, summary) = upload_file(&mut tx, &env, &fam, "alex", foreign.clone()).await?;
    assert_eq!((summary.accepted, summary.queued), (0, 1), "{summary:?}");
    assert!(
        shared_rows(&mut tx, alex).await?.is_empty(),
        "the relative never shows on the profile"
    );
    assert_eq!(count(&mut tx, "select count(*) from family_publication").await?, 0);
    let held = review::list_items(
        &mut tx,
        &ItemQuery {
            document_id: Some(doc),
            status: Some("open".into()),
            ..ItemQuery::default()
        },
    )
    .await?;
    assert_eq!(
        held.iter().map(|i| i.kind.as_str()).collect::<Vec<_>>(),
        ["fhir_unmapped"]
    );

    // control: the same file whose relative names the file's own Patient, as OwnHealth's export
    // writes it, binds the relative to that Patient (another relative, so the held one is no
    // duplicate)
    let again = Rel {
        id: "tomas-export",
        tag: Some("tomas-export"),
        ..TOMAS
    };
    let mut exported = bundle(&mut tx, &fam, "alex", Some("synthetic-alex"), &[again]).await?;
    let own = format!(
        "Patient/{}",
        exported["entry"][0]["resource"]["id"].as_str().expect("patient id")
    );
    exported["entry"][1]["resource"]["patient"]["reference"] = json!(own);
    let (_, summary) = upload_file(&mut tx, &env, &fam, "alex", exported).await?;
    assert_eq!((summary.accepted, summary.queued), (1, 0), "{summary:?}");
    assert_eq!(shared_rows(&mut tx, alex).await?.len(), 1);
    Ok(())
}

/// A relative's `patient.reference` names a Patient only by exact match (#305 review round 4,
/// findings 5 and 8): an absolute reference to another server's Patient with the same id is not
/// the file's Patient, and a reference to a Patient a file without any Patient left out stays held
/// after a person moves the file, because placement vouches for the file's person, not for one the
/// file does not hold.
#[tokio::test]
async fn a_relative_names_its_patient_only_by_exact_reference_even_after_a_move() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (alex, lucia) = (fam.profile("alex"), fam.profile("lucia"));

    // another server's Patient with the profile Patient's id
    let mut other_server = bundle(&mut tx, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    other_server["entry"][0]["fullUrl"] = json!(format!("{BASE}/Patient/subject"));
    other_server["entry"][1]["resource"]["patient"]["reference"] =
        json!("https://fhir.other.example/r4/Patient/subject");
    let (doc, summary) = upload_file(&mut tx, &env, &fam, "alex", other_server.clone()).await?;
    assert_eq!((summary.accepted, summary.queued), (0, 1), "{summary:?}");
    assert!(
        shared_rows(&mut tx, alex).await?.is_empty(),
        "another server's relative never shows"
    );
    assert_eq!(open_kinds(&mut tx, doc).await?, ["fhir_unmapped"]);

    // control: the exact absolute reference binds
    let exact = Rel {
        id: "tomas-exact",
        tag: Some("tomas-exact"),
        ..TOMAS
    };
    let mut same_server = bundle(&mut tx, &fam, "alex", Some("synthetic-alex"), &[exact]).await?;
    same_server["entry"][0]["fullUrl"] = json!(format!("{BASE}/Patient/subject"));
    same_server["entry"][1]["resource"]["patient"]["reference"] = json!(format!("{BASE}/Patient/subject"));
    let (_, summary) = upload_file(&mut tx, &env, &fam, "alex", same_server).await?;
    assert_eq!((summary.accepted, summary.queued), (1, 0), "{summary:?}");

    // a file with no Patient whose relative names one it left out, moved to Lucía by a person
    let absent = Rel {
        id: "tomas-absent",
        tag: Some("tomas-absent"),
        ..TOMAS
    };
    let mut no_patient = bundle(&mut tx, &fam, "alex", None, &[absent]).await?;
    no_patient["entry"].as_array_mut().expect("entries").remove(0);
    no_patient["entry"][0]["resource"]["patient"]["reference"] = json!("Patient/absent");
    let (doc, _) = upload_file(&mut tx, &env, &fam, "alex", no_patient).await?;
    shared::lock_history(&mut tx, fam.household_id).await?;
    let locked = ownhealth_core::review_locks::lock_document_for_change(&mut tx, doc, Some(lucia)).await?;
    intake::close(&mut tx, doc, "moved").await?;
    retract_document_facts_as_system(&mut tx, doc, "document moved to another profile").await?;
    sqlx::query("update document set profile_id = $1, identity_match = null, flags = flags - 'import' where id = $2")
        .bind(lucia)
        .bind(doc)
        .execute(&mut *tx)
        .await?;
    ownhealth_core::documents::rekey_document(&mut tx, &env.blobs, &locked, doc, Some(alex), Some(lucia)).await?;
    intake::mark_placed(&mut tx, doc, lucia).await?;
    let summary = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((summary.accepted, summary.queued), (0, 1), "{summary:?}");
    assert!(
        shared_rows(&mut tx, lucia).await?.is_empty(),
        "placement never confirms a Patient the file does not hold"
    );
    let published: i64 = sqlx::query_scalar("select count(*) from family_publication where document_id = $1")
        .bind(doc)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(published, 0, "the moved file publishes nothing");
    let held = open_kinds(&mut tx, doc).await?;
    assert!(
        !held.is_empty() && held.iter().all(|k| k == "fhir_unmapped"),
        "{held:?}"
    );
    Ok(())
}

/// A file a person moved: its relatives' Patient is vouched for by the move only when it is the
/// Composition's subject, resolved exactly. A Composition that names a Patient the file does not hold
/// (here `Patient/subject` at the Composition's own server, while the file's Patient with that id
/// is another server's) vouches for no one, so its relative waits for review on the new profile; the
/// same file whose Composition names that Patient exactly routes it (#305 review round 6).
#[tokio::test]
async fn a_composition_subject_the_file_does_not_hold_vouches_for_no_relative_after_a_move() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (alex, lucia) = (fam.profile("alex"), fam.profile("lucia"));
    let other = "https://fhir.other.example/r4/Patient/subject";
    for (exact, rel) in [(false, "tomas-composed"), (true, "tomas-composed-exact")] {
        let tomas = Rel {
            id: rel,
            tag: Some(rel),
            ..TOMAS
        };
        let mut file = bundle(&mut tx, &fam, "alex", Some("synthetic-alex"), &[tomas]).await?;
        file["entry"][0]["fullUrl"] = json!(other);
        file["entry"][1]["resource"]["patient"]["reference"] = json!(other);
        let subject = if exact { other } else { "Patient/subject" };
        file["entry"].as_array_mut().expect("entries").push(json!({
            "fullUrl": format!("{BASE}/Composition/summary"),
            "resource": {"resourceType": "Composition", "id": "summary", "status": "final",
                         "type": {"text": "Summary"}, "date": "2026-01-01", "title": "Summary",
                         "author": [{"display": "Synthetic clinic"}], "subject": {"reference": subject}},
        }));
        let (doc, _) = upload_file(&mut tx, &env, &fam, "alex", file).await?;
        // moved to Lucía by a person: the file's Patient is not Lucía
        shared::lock_history(&mut tx, fam.household_id).await?;
        let locked = ownhealth_core::review_locks::lock_document_for_change(&mut tx, doc, Some(lucia)).await?;
        intake::close(&mut tx, doc, "moved").await?;
        retract_document_facts_as_system(&mut tx, doc, "document moved to another profile").await?;
        sqlx::query(
            "update document set profile_id = $1, identity_match = null, flags = flags - 'import' where id = $2",
        )
        .bind(lucia)
        .bind(doc)
        .execute(&mut *tx)
        .await?;
        ownhealth_core::documents::rekey_document(&mut tx, &env.blobs, &locked, doc, Some(alex), Some(lucia)).await?;
        intake::mark_placed(&mut tx, doc, lucia).await?;
        import_fhir(&mut tx, &env.blobs, doc).await?;
        let published: i64 =
            sqlx::query_scalar("select count(*) from family_publication where document_id = $1 and profile_id = $2")
                .bind(doc)
                .bind(lucia)
                .fetch_one(&mut *tx)
                .await?;
        // vouched: the relative publishes on Lucía, or a link decision asks for it there (an ancestor
        // of the same tag already exists from Alex's upload); never held for identity
        let kinds = open_kinds(&mut tx, doc).await?;
        let routed = published == 1 || kinds.iter().any(|k| k == intake::LINK);
        if exact {
            assert!(
                routed && !kinds.iter().any(|k| k == "fhir_unmapped"),
                "control: the exact subject's relative routes after the move: {published} {kinds:?}"
            );
        } else {
            assert!(
                !routed && kinds.iter().any(|k| k == "fhir_unmapped"),
                "a Composition subject the file does not hold vouched for its relative: {published} {kinds:?}"
            );
        }
    }
    Ok(())
}

/// Whether the file `doc` holds the relative `rel` in review for its identity: an open
/// `fhir_unmapped` item for that relative whose reasons say the identity does not match (#328 review
/// round 5: not routing is not enough, an importer that kept the relative as a local row on the
/// profile would not route it either).
async fn held_for_identity(conn: &mut PgConnection, doc: Uuid, rel: &str) -> anyhow::Result<bool> {
    let items = review::list_items(
        conn,
        &ItemQuery {
            document_id: Some(doc),
            status: Some("open".into()),
            ..ItemQuery::default()
        },
    )
    .await?;
    Ok(items.iter().any(|i| {
        i.kind == "fhir_unmapped"
            && i.payload.to_string().contains(rel)
            && i.reasons.iter().any(|r| r == "identity_mismatch")
    }))
}

/// A Patient as the file states `slug`'s person, under `id`, with one identifier.
async fn patient_of(
    conn: &mut PgConnection,
    fam: &Family,
    slug: &str,
    id: &str,
    identifier: (&str, &str),
) -> anyhow::Result<Value> {
    let person = ownhealth_core::access::get_profile(conn, fam.profile(slug))
        .await?
        .expect("profile");
    Ok(json!({
        "resourceType": "Patient", "id": id, "name": [{"text": person.display_name}],
        "birthDate": person.birth_date,
        "identifier": [{"system": identifier.0, "value": identifier.1}],
    }))
}

/// The bundle's identity and the relatives it vouches for come from one resolution of the file's
/// subject (#328 review round 4): a relative of Alex in a file whose first Patient is Lucía never
/// takes Lucía's identity match. Each shape used to resolve the two apart: an identifier-only
/// Composition subject (the identity fell back to the first Patient), the same `Patient.id` at two
/// bases (the identity took the last one indexed), and a file with no Composition and two Patients
/// that a person moved (the first Patient was vouched for). In each, Alex's relative waits for review
/// on Lucía, and Lucía's own relative in the same file routes.
#[tokio::test]
async fn a_relative_of_another_patient_never_takes_the_files_identity() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (alex, lucia) = (fam.profile("alex"), fam.profile("lucia"));
    let one = "https://one.example/fhir";
    let two = "https://two.example/fhir";
    let tagged = |id: &'static str, patient: &str, url: Option<String>| {
        let mut r = relative(Rel {
            id,
            tag: Some(id),
            ..TOMAS
        });
        r["patient"] = json!({"reference": patient});
        let mut e = json!({"resource": r});
        if let Some(url) = url {
            e["fullUrl"] = json!(url);
        }
        e
    };
    let summary = |subject: Value, url: Option<String>| {
        let mut e = json!({"resource": {"resourceType": "Composition", "id": "c", "status": "final",
            "type": {"text": "Summary"}, "date": "2026-01-01", "title": "Summary",
            "author": [{"display": "Synthetic clinic"}], "subject": subject}});
        if let Some(url) = url {
            e["fullUrl"] = json!(url);
        }
        e
    };
    // what reaches Lucía from the file `doc`: whether `rel` published or asks to link there
    async fn routed(conn: &mut PgConnection, doc: Uuid, lucia: Uuid, rel: &str) -> anyhow::Result<bool> {
        let published: i64 = sqlx::query_scalar(
            "select count(*) from family_publication p
               join family_source_observation o on o.id = p.observation_id
              where p.document_id = $1 and p.profile_id = $2 and o.tagged_ancestor = $3",
        )
        .bind(doc)
        .bind(lucia)
        .bind(rel)
        .fetch_one(&mut *conn)
        .await?;
        let asks = open_items(conn, doc)
            .await?
            .into_iter()
            .any(|i| i.profile_id == Some(lucia) && i.kind == intake::LINK && i.payload.to_string().contains(rel));
        Ok(published > 0 || asks)
    }

    // each shape in which Alex's relative took the file's identity on Lucía
    let mut took = Vec::new();

    // 1. an identifier-only Composition subject naming Alex; Lucía is the file's first Patient
    let lucia_p = patient_of(&mut tx, &fam, "lucia", "lucia", (REGISTER, "lucia-1")).await?;
    let alex_p = patient_of(&mut tx, &fam, "alex", "alex", ("urn:mrn", "alex-1")).await?;
    let file = json!({"resourceType": "Bundle", "type": "collection", "entry": [
        {"resource": lucia_p}, {"resource": alex_p},
        tagged("alex-by-identifier", "Patient/alex", None),
        tagged("lucia-by-identifier", "Patient/lucia", None),
        summary(json!({"identifier": {"system": "urn:mrn", "value": "alex-1"}}), None),
    ]});
    let (doc, _) = upload_file(&mut tx, &env, &fam, "lucia", file).await?;
    if routed(&mut tx, doc, lucia, "alex-by-identifier").await?
        || !held_for_identity(&mut tx, doc, "alex-by-identifier").await?
    {
        took.push("an identifier-only Composition subject");
    }
    assert!(
        routed(&mut tx, doc, lucia, "lucia-by-identifier").await?,
        "control: Lucía's own relative routes"
    );

    // 2. the same `Patient.id` at two bases: Alex at the Composition's base, Lucía at another
    let mut alex_p = patient_of(&mut tx, &fam, "alex", "p", ("urn:mrn", "alex-2")).await?;
    let mut lucia_p = patient_of(&mut tx, &fam, "lucia", "p", (REGISTER, "lucia-2")).await?;
    alex_p["id"] = json!("p");
    lucia_p["id"] = json!("p");
    let file = json!({"resourceType": "Bundle", "type": "collection", "entry": [
        {"fullUrl": format!("{one}/Patient/p"), "resource": alex_p},
        {"fullUrl": format!("{two}/Patient/p"), "resource": lucia_p},
        tagged("alex-two-bases", "Patient/p", Some(format!("{one}/FamilyMemberHistory/alex-two-bases"))),
        tagged("lucia-two-bases", "Patient/p", Some(format!("{two}/FamilyMemberHistory/lucia-two-bases"))),
        summary(json!({"reference": "Patient/p"}), Some(format!("{one}/Composition/c"))),
    ]});
    let (doc, _) = upload_file(&mut tx, &env, &fam, "lucia", file).await?;
    if routed(&mut tx, doc, lucia, "alex-two-bases").await?
        || !held_for_identity(&mut tx, doc, "alex-two-bases").await?
    {
        took.push("the same Patient.id at two bases");
    }
    assert!(
        routed(&mut tx, doc, lucia, "lucia-two-bases").await?,
        "control: Lucía's own relative routes"
    );

    // 3. no Composition, Alex first and Lucía second, uploaded to Alex and moved to Lucía by a person
    let alex_p = patient_of(&mut tx, &fam, "alex", "alex", ("urn:mrn", "alex-3")).await?;
    let lucia_p = patient_of(&mut tx, &fam, "lucia", "lucia", (REGISTER, "lucia-3")).await?;
    let file = json!({"resourceType": "Bundle", "type": "collection", "entry": [
        {"resource": alex_p}, {"resource": lucia_p},
        tagged("alex-no-summary", "Patient/alex", None),
    ]});
    let (doc, _) = upload_file(&mut tx, &env, &fam, "alex", file).await?;
    shared::lock_history(&mut tx, fam.household_id).await?;
    let locked = ownhealth_core::review_locks::lock_document_for_change(&mut tx, doc, Some(lucia)).await?;
    intake::close(&mut tx, doc, "moved").await?;
    retract_document_facts_as_system(&mut tx, doc, "document moved to another profile").await?;
    sqlx::query("update document set profile_id = $1, identity_match = null, flags = flags - 'import' where id = $2")
        .bind(lucia)
        .bind(doc)
        .execute(&mut *tx)
        .await?;
    ownhealth_core::documents::rekey_document(&mut tx, &env.blobs, &locked, doc, Some(alex), Some(lucia)).await?;
    intake::mark_placed(&mut tx, doc, lucia).await?;
    import_fhir(&mut tx, &env.blobs, doc).await?;
    if routed(&mut tx, doc, lucia, "alex-no-summary").await?
        || !open_kinds(&mut tx, doc).await?.iter().any(|k| k == "fhir_unmapped")
    {
        took.push("no Composition, two Patients, moved by a person");
    }
    assert!(
        took.is_empty(),
        "Alex's relative took the file's identity on Lucía: {took:?}"
    );
    Ok(())
}

/// A family approval takes its profile in the mode its writes need before it locks the file: while
/// another transaction holds the profile `FOR SHARE` (a bulk review of the same file does), the
/// approval waits holding nothing of the file, so the other transaction can still lock the
/// document and no deadlock forms (#305 review round 2, finding 6).
#[tokio::test]
async fn a_family_approval_waits_for_its_profile_before_the_file() -> R {
    let env = Env::new().await?;
    let pool = env.db.pool.clone();
    let mut c = pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (lucia, alex) = (fam.profile("lucia"), fam.user("alex"));
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    tx.commit().await?;
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (doc, _) = upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia"), &[TOMAS]).await?;
    tx.commit().await?;
    let item = one_item(&mut c, doc, intake::LINK).await?;
    let digest = intake::preview(&mut c, &item, alex, None).await?["digest"].clone();

    // B: a shared lock on Lucía's profile, as a bulk review of the file holds
    let mut b = pool.begin().await?;
    sqlx::query("select id from profile where id = $1 for share")
        .bind(lucia)
        .execute(&mut *b)
        .await?;
    // A: the approval, in its own transaction
    let mut a = pool.acquire().await?;
    let a_pid: i32 = sqlx::query_scalar("select pg_backend_pid()").fetch_one(&mut *a).await?;
    let approval = tokio::spawn(async move {
        let mut tx = sqlx::Connection::begin(&mut *a).await?;
        let out = review::accept(&mut tx, item.id, alex, Some(&json!({"digest_seen": digest}))).await;
        tx.commit().await?;
        anyhow::Ok(out)
    });
    let mut waiting = false;
    for _ in 0..200 {
        let event: Option<String> = sqlx::query_scalar("select wait_event_type from pg_stat_activity where pid = $1")
            .bind(a_pid)
            .fetch_optional(&mut *c)
            .await?
            .flatten();
        if event.as_deref() == Some("Lock") {
            waiting = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(waiting, "positive control: the approval waits on B");
    // a conflicting lock: a share lock the approval took on the file would refuse it
    let doc_lock = sqlx::query("select id from document where id = $1 for update nowait")
        .bind(doc)
        .execute(&mut *b)
        .await;
    assert!(
        doc_lock.is_ok(),
        "the waiting approval holds no lock on the file: {doc_lock:?}"
    );
    b.rollback().await?;
    let accepted = approval.await??;
    assert!(accepted.is_ok(), "{accepted:?}");
    assert_eq!(shared_rows(&mut c, lucia).await?.len(), 1);
    Ok(())
}

/// A retraction that found its file untracked and took no history head starts over with the head
/// first when a first family import adds the file's placements before the retraction holds the
/// profile: it never goes on to write the file's history with the head taken late (#305 review
/// round 2, finding 6).
#[tokio::test]
async fn a_file_tracked_while_its_retraction_locks_puts_the_head_first() -> R {
    use ownhealth_core::testing::{arm, disarm};
    const POINT: &str = "family.document_event.untracked";
    let env = Env::new().await?;
    let pool = env.db.pool.clone();
    let mut c = pool.acquire().await?;
    let fam = family(&mut c).await?;
    // a family file with no relative yet: no placement, so no head
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (doc, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[]).await?;
    tx.commit().await?;
    assert!(
        !intake::tracked(&mut c, doc).await?,
        "positive control: the file starts untracked"
    );

    let point = arm(POINT, doc);
    let mut a = pool.acquire().await?;
    let a_pid: i32 = sqlx::query_scalar("select pg_backend_pid()").fetch_one(&mut *a).await?;
    let mut retraction = tokio::spawn(async move {
        let mut tx = sqlx::Connection::begin(&mut *a).await?;
        lock_export_of(&mut tx, doc).await?;
        tx.rollback().await?;
        anyhow::Ok(())
    });
    ownhealth_core::testing::reached(POINT, doc, &point, &mut retraction, std::time::Duration::from_secs(60)).await?;
    disarm(POINT, doc);
    // the first family import commits the file's placement meanwhile
    sqlx::query(
        "insert into family_document_placement (document_id, generation, household_id, profile_id, opened_in)
         select id, 1, household_id, profile_id, 1 from document where id = $1",
    )
    .bind(doc)
    .execute(&mut *c)
    .await?;
    // a family write holds the head
    let mut b = pool.begin().await?;
    shared::lock_history(&mut b, fam.household_id).await?;
    point.resume.notify_one();
    let mut waiting = false;
    for _ in 0..200 {
        if retraction.is_finished() {
            break;
        }
        let event: Option<String> = sqlx::query_scalar("select wait_event_type from pg_stat_activity where pid = $1")
            .bind(a_pid)
            .fetch_optional(&mut *c)
            .await?
            .flatten();
        if event.as_deref() == Some("Lock") {
            waiting = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // the waiting retraction let go of what it held: B, holding the head, takes the profile and the
    // file at once, which a retraction that took the head late, still holding both, would refuse
    if waiting {
        for (table, id) in [("profile", fam.profile("alex")), ("document", doc)] {
            let free = sqlx::query(sqlx::AssertSqlSafe(format!(
                "select 1 from {table} where id = $1 for update nowait"
            )))
            .bind(id)
            .execute(&mut *b)
            .await;
            assert!(
                free.is_ok(),
                "the waiting retraction still holds {table} {id}: {free:?}"
            );
        }
    }
    b.rollback().await?;
    retraction.await??;
    assert!(
        waiting,
        "the retraction waits for the history head once the file is tracked"
    );
    Ok(())
}

/// `bundle` with a condition on each relative.
async fn with_condition(
    conn: &mut PgConnection,
    fam: &Family,
    slug: &str,
    patient: &str,
    rels: &[Rel<'_>],
) -> anyhow::Result<Value> {
    let mut file = bundle(conn, fam, slug, Some(patient), rels).await?;
    for entry in file["entry"].as_array_mut().expect("entries").iter_mut().skip(1) {
        entry["resource"]["condition"] = json!([{"code": {"coding": [{"system": "http://snomed.info/sct",
            "code": "22298006", "display": "Myocardial infarction"}], "text": "Heart attack"}}]);
    }
    Ok(file)
}

/// A moved file whose relatives route again settles every outcome on the new profile, with every
/// field the file gave the relative: a stream the new profile keeps local adds the relative there,
/// and a link the new profile is asked about keeps the relative's conditions when it is kept local
/// (#305 review round 2, finding 7).
#[tokio::test]
async fn a_moved_file_brings_every_field_of_its_relative() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (sam, lucia, user) = (fam.profile("sam"), fam.profile("lucia"), fam.user("alex"));
    let local_rows = async |conn: &mut PgConnection, profile: Uuid| -> anyhow::Result<Vec<Member>> {
        Ok(family::list(conn, profile, true)
            .await?
            .into_iter()
            .filter(|m| m.ancestor_id.is_none() && m.relationship == "GGRFTH")
            .collect())
    };
    let file = with_condition(&mut tx, &fam, "alex", "synthetic-alex", &[TOMAS]).await?;
    let (moved, _) = upload_file(&mut tx, &env, &fam, "alex", file.clone()).await?;
    let (second, _) = upload_file(&mut tx, &env, &fam, "alex", file).await?;
    assert_eq!(the_shared(&mut tx, fam.profile("alex")).await?.conditions.0.len(), 1);

    // Sam keeps the same stream local
    let differs = Rel { died: "1950", ..TOMAS };
    let (kept, _) = upload(&mut tx, &env, &fam, "sam", Some("synthetic-alex"), &[differs]).await?;
    let item = one_item(&mut tx, kept, intake::LINK).await?;
    let keep = intake::preview(&mut tx, &item, fam.user("sam"), None).await?["keep_digest"].clone();
    review::accept(
        &mut tx,
        item.id,
        fam.user("sam"),
        Some(&json!({"keep_local": true, "digest_seen": keep})),
    )
    .await?;
    let before = local_rows(&mut tx, sam).await?.len();
    move_file(&mut tx, moved, sam).await?;
    let rows = local_rows(&mut tx, sam).await?;
    assert_eq!(
        rows.len(),
        before + 1,
        "the moved file's relative stays on Sam, local: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|m| m.death_date.as_deref() == Some("1951") && m.conditions.0.len() == 1)
    );

    // Lucía has no binding: she is asked, and keeping it local keeps its condition
    move_file(&mut tx, second, lucia).await?;
    let asked = one_item(&mut tx, second, intake::LINK).await?;
    let keep = intake::preview(&mut tx, &asked, user, None).await?["keep_digest"].clone();
    review::accept(
        &mut tx,
        asked.id,
        user,
        Some(&json!({"keep_local": true, "digest_seen": keep})),
    )
    .await?;
    let rows = local_rows(&mut tx, lucia).await?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].conditions.0.len(), 1, "the condition comes with the relative");
    Ok(())
}

/// A FHIR file a person moved to another profile is read again there with the person's placement
/// standing in for the identity check of its shared relatives: the relative reaches the shared
/// route of the new profile instead of waiting in local review for an identity the person already
/// decided (#305 review round 2, finding 7).
#[tokio::test]
async fn a_moved_fhir_file_routes_its_relatives_on_the_new_profile() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let lucia = fam.profile("lucia");
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    let (doc, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    // the move as `assign_document_as_system` makes it, then the re-import its job runs
    shared::lock_history(&mut tx, fam.household_id).await?;
    let locked = ownhealth_core::review_locks::lock_document_for_change(&mut tx, doc, Some(lucia)).await?;
    intake::close(&mut tx, doc, "moved").await?;
    retract_document_facts_as_system(&mut tx, doc, "document moved to another profile").await?;
    sqlx::query("update document set profile_id = $1, identity_match = null, flags = flags - 'import' where id = $2")
        .bind(lucia)
        .bind(doc)
        .execute(&mut *tx)
        .await?;
    ownhealth_core::documents::rekey_document(
        &mut tx,
        &env.blobs,
        &locked,
        doc,
        Some(fam.profile("alex")),
        Some(lucia),
    )
    .await?;
    intake::mark_placed(&mut tx, doc, lucia).await?;
    let summary = import_fhir(&mut tx, &env.blobs, doc).await?;
    // the relative publishes on Lucía, or a link decision asks for it there: never held for identity
    let held = review::list_items(
        &mut tx,
        &ItemQuery {
            document_id: Some(doc),
            status: Some("open".into()),
            ..ItemQuery::default()
        },
    )
    .await?;
    assert!(held.iter().all(|i| i.kind == intake::LINK), "{held:?} {summary:?}");
    for item in &held {
        approve(&mut tx, item, fam.user("alex"), json!({})).await?;
    }
    assert_eq!(shared_rows(&mut tx, lucia).await?.len(), 1, "{summary:?}");
    Ok(())
}

/// A corrected relative nobody holds any more comes back when its profile uploads the same version
/// again: the preview offers an explicit restoration that shows none of its retained facts, and the
/// approval keeps every authored change (#305 review round 2, finding 5).
#[tokio::test]
async fn a_corrected_relative_nobody_holds_comes_back_with_its_corrections() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (sam, user) = (fam.profile("sam"), fam.user("sam"));
    let (first, _) = upload(&mut tx, &env, &fam, "sam", Some("synthetic-sam"), &[TOMAS]).await?;
    let ancestor = the_shared(&mut tx, sam).await?.ancestor_id.expect("shared");
    shared::lock_history(&mut tx, fam.household_id).await?;
    ancestors::lock(&mut tx, &[ancestor]).await?;
    let changes = shared::ChangeSet {
        actor: Some(user),
        reason: Some("synthetic correction"),
        ..shared::ChangeSet::default()
    };
    let note = "a note a person wrote";
    shared::author(
        &mut tx,
        ancestor,
        &changes,
        &[(resolve::Unit::Notes, resolve::Op::Set(json!(note)))],
    )
    .await?;
    retract_document_facts_as_system(&mut tx, first, "synthetic withdrawal").await?;
    assert!(shared_rows(&mut tx, sam).await?.is_empty(), "nobody holds the relative");

    let (doc, _) = upload(&mut tx, &env, &fam, "sam", Some("synthetic-sam"), &[TOMAS]).await?;
    let item = one_item(&mut tx, doc, intake::CHANGE).await?;
    let preview = intake::preview(&mut tx, &item, user, None).await?;
    assert_eq!(preview["restores"], json!(true), "{preview}");
    assert_eq!(preview["fields"], json!([]));
    assert!(
        !preview.to_string().contains(note),
        "no retained fact shows before the restoration"
    );
    let typed = try_accept(
        &mut tx,
        item.id,
        user,
        json!({"digest_seen": preview["digest"], "choices": {"notes": "keep"}}),
    )
    .await?;
    assert!(
        matches!(typed, Some(Error::Invalid(_))),
        "a restoration offers no field: {typed:?}"
    );
    approve(&mut tx, &item, user, json!({})).await?;
    let row = the_shared(&mut tx, sam).await?;
    assert_eq!((row.ancestor_id, row.notes.as_deref()), (Some(ancestor), Some(note)));
    assert_eq!(row.death_date.as_deref(), Some("1951"));
    Ok(())
}

/// An "adopt?" suggestion whose preview offers to restore a corrected relative nobody holds any more
/// is one its approval takes: the preview and the approval agree, the local relative becomes the
/// shared one, and every authored change stays (#305 review round 3, finding 2).
#[tokio::test]
async fn an_adoption_takes_the_restoration_its_preview_offers() -> R {
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (sam, user) = (fam.profile("sam"), fam.user("sam"));
    let (tagged, _) = upload(&mut tx, &env, &fam, "sam", Some("synthetic-sam"), &[TOMAS]).await?;
    let ancestor = the_shared(&mut tx, sam).await?.ancestor_id.expect("shared");
    // an untagged copy from another source, adopted: its version is published from Sam's profile
    let plain = Rel { tag: None, ..TOMAS };
    let (first, _) = upload(&mut tx, &env, &fam, "sam", Some("synthetic-sam-b"), &[plain]).await?;
    let adopt = one_item(&mut tx, first, intake::ADOPT).await?;
    approve(&mut tx, &adopt, user, json!({})).await?;
    // a person corrects the relative, then both files leave
    shared::lock_history(&mut tx, fam.household_id).await?;
    ancestors::lock(&mut tx, &[ancestor]).await?;
    let changes = shared::ChangeSet {
        actor: Some(user),
        reason: Some("synthetic correction"),
        ..shared::ChangeSet::default()
    };
    let note = "a note a person wrote";
    shared::author(
        &mut tx,
        ancestor,
        &changes,
        &[(resolve::Unit::Notes, resolve::Op::Set(json!(note)))],
    )
    .await?;
    retract_document_facts_as_system(&mut tx, tagged, "synthetic withdrawal").await?;
    retract_document_facts_as_system(&mut tx, first, "synthetic withdrawal").await?;
    assert!(shared_rows(&mut tx, sam).await?.is_empty(), "nobody holds the relative");

    // the same version again, with a local relative of Sam's that it suggests adopting
    let (doc, _) = upload(&mut tx, &env, &fam, "sam", Some("synthetic-sam-b"), &[plain]).await?;
    let observed: Uuid = sqlx::query_scalar("select id from family_source_observation where document_id = $1")
        .bind(doc)
        .fetch_one(&mut *tx)
        .await?;
    let obs = intake::observation(&mut tx, observed).await?.expect("observation");
    let mut typed = family::MemberIn::new(sam, "GGRFTH");
    typed.display_name = Some("Tomás Ortega".into());
    typed.deceased = true;
    typed.death_date = Some("1951".into());
    let src = SrcRef::New(SrcIn {
        profile_id: Some(sam),
        ..SrcIn::new("manual")
    });
    let local = family::add(&mut tx, &typed, &src, "person", None, None).await?;
    let item = intake::suggest_adopt(&mut tx, &obs, sam, local.id, ancestor).await?;
    let item = review::get_item(&mut tx, item).await?.expect("item");

    let preview = intake::preview(&mut tx, &item, user, None).await?;
    assert_eq!(preview["restores"], json!(true), "{preview}");
    assert_eq!(preview["fields"], json!([]));
    assert!(
        !preview.to_string().contains(note),
        "no retained fact shows before the restoration"
    );
    let accepted = review::accept(&mut tx, item.id, user, Some(&json!({"digest_seen": preview["digest"]}))).await;
    assert!(
        accepted.is_ok(),
        "the approval takes what the preview offered: {accepted:?}"
    );
    let row = the_shared(&mut tx, sam).await?;
    assert_eq!((row.ancestor_id, row.notes.as_deref()), (Some(ancestor), Some(note)));
    let local = family::get(&mut tx, local.id).await?.expect("local row");
    assert_eq!(local.status, "superseded", "the local relative became the shared one");
    Ok(())
}

/// A person who links a relative to a profile whose file endpoint no file supports any more makes
/// that endpoint a manual link, which shows: the share never answers success while the relative
/// stays hidden there (#305 review round 2, finding 5).
#[tokio::test]
async fn a_manual_link_wakes_a_dormant_file_endpoint() -> R {
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (alex, lucia, user) = (fam.profile("alex"), fam.profile("lucia"), fam.user("alex"));
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    let (linked, _) = upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia"), &[TOMAS]).await?;
    let link = one_item(&mut tx, linked, intake::LINK).await?;
    approve(&mut tx, &link, user, json!({})).await?;
    // a person draws Tomás into Lucía's pedigree while the file endpoint shows
    let endpoint = the_shared(&mut tx, lucia).await?.id;
    let edge = family::EdgeIn {
        profile_id: lucia,
        from_member_id: endpoint,
        to_member_id: None,
        relationship: family::EDGE_PARENT_OF.into(),
    };
    let manual_src = SrcRef::New(SrcIn {
        profile_id: Some(lucia),
        ..SrcIn::new("manual")
    });
    family::add_edge(&mut tx, &edge, &manual_src, "person", None).await?;
    retract_document_facts_as_system(&mut tx, linked, "synthetic withdrawal").await?;
    assert!(
        shared_rows(&mut tx, lucia).await?.is_empty(),
        "Lucía's endpoint is dormant"
    );

    let source = the_shared(&mut tx, alex).await?;
    let src = SrcRef::New(SrcIn {
        profile_id: Some(lucia),
        ..SrcIn::new("manual")
    });
    ancestors::link_descendant(&mut tx, &source, lucia, "GGRFTH", false, user, &src).await?;
    let rows = shared_rows(&mut tx, lucia).await?;
    assert_eq!(rows.len(), 1, "the link shows on Lucía");
    assert_eq!(rows[0].ancestor_id, source.ancestor_id);
    // the edge follows the relative to its manual link (#305 review round 4)
    let edges: Vec<Uuid> =
        sqlx::query_scalar("select from_member_id from family_edge where profile_id = $1 and status = 'current'")
            .bind(lucia)
            .fetch_all(&mut *tx)
            .await?;
    assert_eq!(edges, [rows[0].id], "the pedigree edge points at the visible relative");
    Ok(())
}

/// A manual link that replaces a dormant file endpoint shows in a read of the history from the
/// version it was made at, not across the time no file supported the endpoint; a read from the
/// time the file still did shows the link (#305 review round 4).
#[tokio::test]
async fn a_manual_link_on_a_dormant_endpoint_does_not_show_in_the_gap_before_it() -> R {
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let env = Env::new().await?;
    let mut c = env.db.pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (alex, lucia, user) = (fam.profile("alex"), fam.profile("lucia"), fam.user("alex"));
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    tx.commit().await?;
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (linked, _) = upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia"), &[TOMAS]).await?;
    tx.commit().await?;
    let link = one_item(&mut c, linked, intake::LINK).await?;
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    approve(&mut tx, &link, user, json!({})).await?;
    tx.commit().await?;
    let shown = shared::capture(&mut c, fam.household_id).await?;
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    retract_document_facts_as_system(&mut tx, linked, "synthetic withdrawal").await?;
    tx.commit().await?;
    let gap = shared::capture(&mut c, fam.household_id).await?;
    assert!(
        gap.version > shown.version,
        "positive control: the retraction is a later version"
    );

    let source = the_shared(&mut c, alex).await?;
    let src = SrcRef::New(SrcIn {
        profile_id: Some(lucia),
        ..SrcIn::new("manual")
    });
    ancestors::link_descendant(&mut c, &source, lucia, "GGRFTH", false, user, &src).await?;
    let manual = the_shared(&mut c, lucia).await?.id;
    let after = shared::capture(&mut c, fam.household_id).await?;
    assert!(
        shared::link_visible_at(&mut c, manual, shown).await?,
        "the file showed it then"
    );
    assert!(
        !shared::link_visible_at(&mut c, manual, gap).await?,
        "no file and no person showed it in the gap"
    );
    assert!(
        shared::link_visible_at(&mut c, manual, after).await?,
        "the person's link shows it"
    );
    Ok(())
}

/// A value a reviewer keeps from a sensitive file stays sensitive after that file leaves: the
/// authored change that keeps it carries the sensitivity of the support it came from, so an
/// ordinary reader never sees it once the sensitive file is retracted (#305 review round 2,
/// finding 3).
#[tokio::test]
async fn a_value_kept_from_a_sensitive_file_stays_sensitive() -> R {
    use ownhealth_core::access::{Principal, effective_permission, set_grant};
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (alex, owner) = (fam.profile("alex"), fam.user("alex"));
    set_grant(&mut tx, fam.user("sam"), alex, "caregiver", None, Some(owner), None).await?;
    let reader = effective_permission(&mut tx, &Principal::session(fam.user("sam"), fam.household_id), alex).await?;
    let secret = "a note only the sensitive file has";
    let v1 = Rel {
        version: Some("1"),
        notes: Some(secret),
        ..TOMAS
    };
    let (sensitive, _) = sensitive_upload(&mut tx, &env, &fam, "alex", "synthetic-alex", &[v1]).await?;
    let v2 = Rel {
        version: Some("2"),
        notes: Some("an ordinary note"),
        ..TOMAS
    };
    let (ordinary, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[v2]).await?;
    let item = one_item(&mut tx, ordinary, intake::CHANGE).await?;
    approve(&mut tx, &item, owner, json!({"choices": {"notes": "keep"}})).await?;
    let endpoint = the_shared(&mut tx, alex).await?;
    assert_eq!(
        endpoint.notes.as_deref(),
        Some(secret),
        "the kept note shows to its owner"
    );

    retract_document_facts_as_system(&mut tx, sensitive, "synthetic withdrawal").await?;
    assert_eq!(
        shared::endpoint_access(&mut tx, endpoint.id).await?,
        (true, true),
        "the relative stays sensitive while the kept value does"
    );
    let ancestor = endpoint.ancestor_id.expect("a shared relative");
    let resolved = shared::current(&mut tx, &[ancestor]).await?;
    assert!(
        resolved.get(&ancestor).is_some_and(|(r, _)| r.sensitive),
        "the resolver keeps it sensitive too"
    );
    let shown = family::gate::relative(&mut tx, &reader, endpoint.id, family::Cutoff::Now).await?;
    assert!(
        shown.as_ref().is_none_or(|m| m.notes.as_deref() != Some(secret)),
        "an ordinary reader never sees the kept value: {shown:?}"
    );
    Ok(())
}

/// A value typed in review is decoded strictly, checked as part of the whole relative the editor
/// would save, conditions included, and stored in the form that check validated (#305 review round
/// 2, finding 11).
#[tokio::test]
async fn a_typed_value_is_checked_and_stored_in_its_canonical_form() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));
    let v1 = Rel {
        version: Some("1"),
        ..TOMAS
    };
    let file = with_condition(&mut tx, &fam, "alex", "synthetic-alex", &[v1]).await?;
    upload_file(&mut tx, &env, &fam, "alex", file).await?;
    let v2 = Rel {
        version: Some("2"),
        died: "1952",
        ..TOMAS
    };
    let mut file = with_condition(&mut tx, &fam, "alex", "synthetic-alex", &[v2]).await?;
    file["entry"][1]["resource"]["condition"][0]["onsetAge"] =
        json!({"value": 60, "unit": "a", "system": "http://unitsofmeasure.org", "code": "a"});
    let (d2, _) = upload_file(&mut tx, &env, &fam, "alex", file).await?;
    let item = one_item(&mut tx, d2, intake::CHANGE).await?;
    let preview = intake::preview(&mut tx, &item, user, None).await?;
    let fields: Vec<String> = preview["fields"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f["field"].as_str().map(String::from))
        .collect();
    let condition = fields
        .iter()
        .find(|f| f.starts_with("condition:"))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no condition on offer: {fields:?}"))?;
    let digest = preview["digest"].clone();
    let typed = |field: &str, value: Value| json!({"digest_seen": digest, "choices": {field: {"value": value}}});

    for (field, value) in [
        (condition.as_str(), json!({"kind": "no-such-condition"})),
        (condition.as_str(), json!({"kind": "mi", "onset_age": 200})),
        ("death", json!({"date": 1950, "year": 1950})),
    ] {
        let refused = try_accept(&mut tx, item.id, user, typed(field, value.clone())).await?;
        assert!(
            matches!(refused, Some(Error::Invalid(_))),
            "{field} {value}: {refused:?}"
        );
    }
    review::accept(&mut tx, item.id, user, Some(&typed("death", json!({"date": "1950"})))).await?;
    let stored: Value = sqlx::query_scalar(
        "select value from family_authored_change where unit = 'death' and op = 'set' order by seq desc limit 1",
    )
    .fetch_one(&mut *tx)
    .await?;
    // the typed date carries no precision; the validated member's date does, and that is stored
    assert_eq!(
        stored,
        json!({"date": "1950", "precision": "year"}),
        "the stored value is the validated one"
    );
    assert_eq!(the_shared(&mut tx, alex).await?.death_date.as_deref(), Some("1950"));
    Ok(())
}

/// Whether the tagged relative `rel` of the file `doc` reached `profile`: it published there, or a
/// link decision asks about it there.
async fn routed_on(conn: &mut PgConnection, doc: Uuid, profile: Uuid, rel: &str) -> anyhow::Result<bool> {
    let published: i64 = sqlx::query_scalar(
        "select count(*) from family_publication p
           join family_source_observation o on o.id = p.observation_id
          where p.document_id = $1 and p.profile_id = $2 and o.tagged_ancestor = $3",
    )
    .bind(doc)
    .bind(profile)
    .bind(rel)
    .fetch_one(&mut *conn)
    .await?;
    let asks = open_items(conn, doc)
        .await?
        .into_iter()
        .any(|i| i.profile_id == Some(profile) && i.kind == intake::LINK && i.payload.to_string().contains(rel));
    Ok(published > 0 || asks)
}

/// A person moves the file `doc` from `from` to `to`, and the import runs again there.
async fn move_by_person(conn: &mut PgConnection, env: &Env, fam: &Family, doc: Uuid, from: Uuid, to: Uuid) -> R {
    shared::lock_history(conn, fam.household_id).await?;
    let locked = ownhealth_core::review_locks::lock_document_for_change(&mut *conn, doc, Some(to)).await?;
    intake::close(conn, doc, "moved").await?;
    retract_document_facts_as_system(conn, doc, "document moved to another profile").await?;
    sqlx::query("update document set profile_id = $1, identity_match = null, flags = flags - 'import' where id = $2")
        .bind(to)
        .bind(doc)
        .execute(&mut *conn)
        .await?;
    ownhealth_core::documents::rekey_document(conn, &env.blobs, &locked, doc, Some(from), Some(to)).await?;
    intake::mark_placed(conn, doc, to).await?;
    import_fhir(conn, &env.blobs, doc).await?;
    Ok(())
}

/// A file vouches only for the subject it resolves (#328 review round 5). Each file is Alex's, holds
/// one tagged relative and is moved to Lucía by a person; the move stands in for the identity check
/// only when the file's subject resolves to the relative's Patient, or when the file names no one and
/// holds no Patient. In every other shape the relative waits for review on Lucía:
///
/// - two Compositions that name two Patients (Gemini 1: the first one alone decided);
/// - a Composition with no subject beside one that names a Patient the file does not hold (Gemini 1);
/// - a Composition whose `fullUrl` is a `urn:uuid:`, or a RESTful one without its id, naming
///   `Patient/p` beside the one Patient with that id at a server (Gemini 2: base isolation);
/// - a file with no Patient whose Composition names one it does not hold, and a relative that names
///   no one (CodeRabbit r4864809631: an unresolved subject passed for an absent one);
/// - a Composition subject that is a display alone (Gemini 7).
#[tokio::test]
async fn a_moved_file_vouches_only_for_the_subject_it_resolves() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (alex, lucia) = (fam.profile("alex"), fam.profile("lucia"));
    let two = "https://two.example/fhir";
    let tagged = |id: &str, patient: Option<&str>, url: Option<String>| {
        let mut r = relative(Rel {
            id,
            tag: Some(id),
            ..TOMAS
        });
        match patient {
            Some(p) => r["patient"] = json!({"reference": p}),
            None => {
                r.as_object_mut().expect("an object").shift_remove("patient");
            }
        }
        let mut e = json!({"resource": r});
        if let Some(url) = url {
            e["fullUrl"] = json!(url);
        }
        e
    };
    let summary = |id: &str, subject: Option<Value>, url: Option<&str>| {
        let mut c = json!({"resourceType": "Composition", "status": "final", "type": {"text": "Summary"},
            "date": "2026-01-01", "title": "Summary", "author": [{"display": "Synthetic clinic"}]});
        if !id.is_empty() {
            c["id"] = json!(id);
        }
        if let Some(subject) = subject {
            c["subject"] = subject;
        }
        let mut e = json!({"resource": c});
        if let Some(url) = url {
            e["fullUrl"] = json!(url);
        }
        e
    };
    let alex_p = patient_of(&mut tx, &fam, "alex", "alex", (REGISTER, "alex-r5")).await?;
    let mut alex_at_two = alex_p.clone();
    alex_at_two["id"] = json!("p");
    let bruno = json!({"resourceType": "Patient", "id": "bruno", "name": [{"text": "Bruno Synthetic"}],
                       "birthDate": "1950-01-01"});
    let reference = |r: &str| Some(json!({"reference": r}));
    // (what the shape shows, the file's entries, whether the move vouches for the relative)
    let shapes: Vec<(&str, Vec<Value>, bool)> = vec![
        (
            "r5-two-summaries",
            vec![
                json!({"resource": alex_p.clone()}),
                json!({"resource": bruno.clone()}),
                summary("c1", reference("Patient/alex"), None),
                summary("c2", reference("Patient/bruno"), None),
                tagged("r5-two-summaries", Some("Patient/alex"), None),
            ],
            false,
        ),
        (
            "r5-unnamed-then-absent",
            vec![
                json!({"resource": alex_p.clone()}),
                summary("c1", None, None),
                summary("c2", reference("Patient/nobody"), None),
                tagged("r5-unnamed-then-absent", Some("Patient/alex"), None),
            ],
            false,
        ),
        (
            "r5-urn-summary",
            vec![
                json!({"fullUrl": format!("{two}/Patient/p"), "resource": alex_at_two.clone()}),
                summary(
                    "c",
                    reference("Patient/p"),
                    Some("urn:uuid:0b6f4c1e-2d3a-4e5f-8a9b-1c2d3e4f5a6b"),
                ),
                tagged(
                    "r5-urn-summary",
                    Some("Patient/p"),
                    Some(format!("{two}/FamilyMemberHistory/r5-urn-summary")),
                ),
            ],
            false,
        ),
        (
            "r5-idless-summary",
            vec![
                json!({"fullUrl": format!("{two}/Patient/p"), "resource": alex_at_two.clone()}),
                summary(
                    "",
                    reference("Patient/p"),
                    Some("https://one.example/fhir/Composition/c"),
                ),
                tagged(
                    "r5-idless-summary",
                    Some("Patient/p"),
                    Some(format!("{two}/FamilyMemberHistory/r5-idless-summary")),
                ),
            ],
            false,
        ),
        (
            "r5-no-patient",
            vec![
                summary("c", reference("Patient/nobody"), None),
                tagged("r5-no-patient", None, None),
            ],
            false,
        ),
        (
            "r5-display",
            vec![
                json!({"resource": alex_p.clone()}),
                summary("c", Some(json!({"display": "Someone Else"})), None),
                tagged("r5-display", Some("Patient/alex"), None),
            ],
            false,
        ),
        // controls: the summary names the relative's Patient; the file names no one and holds no
        // Patient, and neither does its relative
        (
            "r5-named",
            vec![
                json!({"resource": alex_p.clone()}),
                summary("c", reference("Patient/alex"), None),
                tagged("r5-named", Some("Patient/alex"), None),
            ],
            true,
        ),
        ("r5-file-wide", vec![tagged("r5-file-wide", None, None)], true),
    ];
    let mut wrong = Vec::new();
    for (shape, entries, vouched) in shapes {
        let file = json!({"resourceType": "Bundle", "type": "collection", "entry": entries});
        let (doc, _) = upload_file(&mut tx, &env, &fam, "alex", file).await?;
        move_by_person(&mut tx, &env, &fam, doc, alex, lucia).await?;
        let routed = routed_on(&mut tx, doc, lucia, shape).await?;
        let held = review::list_items(
            &mut tx,
            &ItemQuery {
                document_id: Some(doc),
                status: Some("open".into()),
                ..ItemQuery::default()
            },
        )
        .await?
        .iter()
        .any(|i| i.kind == "fhir_unmapped" && i.profile_id == Some(lucia) && i.payload.to_string().contains(shape));
        if routed != vouched || held == vouched {
            wrong.push(format!("{shape}: routed {routed}, held {held}, want vouched {vouched}"));
        }
    }
    assert!(wrong.is_empty(), "a move vouched for the wrong relatives: {wrong:#?}");
    Ok(())
}

/// The file's identity match holds only for what names the file's subject (CodeRabbit r4864809631's
/// sibling r4864809617): in a file about Lucía (an identifier-only summary) whose first Patient is
/// Alex, a Condition and an Observation that name Alex are matched as Alex's and wait for review,
/// while Lucía's own are accepted.
#[tokio::test]
async fn a_record_of_another_patient_never_takes_the_files_identity() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let lucia = fam.profile("lucia");
    let alex_p = patient_of(&mut tx, &fam, "alex", "alex", ("urn:mrn", "alex-r5")).await?;
    let lucia_p = patient_of(&mut tx, &fam, "lucia", "lucia", (REGISTER, "lucia-r5")).await?;
    let condition = |id: &str, subject: &str| {
        json!({"resource": {"resourceType": "Condition", "id": id,
            "clinicalStatus": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-clinical", "code": "active"}]},
            "verificationStatus": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-ver-status", "code": "confirmed"}]},
            "code": {"coding": [{"system": "http://snomed.info/sct", "code": "195967001", "display": "Asthma"}]},
            "subject": {"reference": subject}}})
    };
    let ferritin = |id: &str, subject: &str| {
        json!({"resource": {"resourceType": "Observation", "id": id, "status": "final",
            "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "laboratory"}]}],
            "code": {"coding": [{"system": "http://loinc.org", "code": "2276-4", "display": "Ferritin"}]},
            "subject": {"reference": subject}, "effectiveDateTime": "2026-06-02T09:00:00+02:00",
            "valueQuantity": {"value": 85, "unit": "ng/mL", "system": "http://unitsofmeasure.org", "code": "ng/mL"}}})
    };
    let file = json!({"resourceType": "Bundle", "type": "collection", "entry": [
        {"resource": alex_p}, {"resource": lucia_p},
        {"resource": {"resourceType": "Composition", "id": "c", "status": "final", "type": {"text": "Summary"},
            "date": "2026-01-01", "title": "Summary", "author": [{"display": "Synthetic clinic"}],
            "subject": {"identifier": {"system": REGISTER, "value": "lucia-r5"}}}},
        condition("asthma-alex", "Patient/alex"),
        condition("asthma-lucia", "Patient/lucia"),
        ferritin("ferritin-alex", "Patient/alex"),
        ferritin("ferritin-lucia", "Patient/lucia"),
    ]});
    let (doc, _) = upload_file(&mut tx, &env, &fam, "lucia", file).await?;
    let conditions: Vec<String> = sqlx::query_scalar(
        "select c.fhir->>'id' from condition c join src s on s.id = c.src_id
          where s.document_id = $1 and c.profile_id = $2 order by 1",
    )
    .bind(doc)
    .bind(lucia)
    .fetch_all(&mut *tx)
    .await?;
    let readings: i64 = sqlx::query_scalar(
        "select count(*) from observation o left join src s on s.id = o.src_id
          where (o.document_id = $1 or s.document_id = $1) and o.profile_id = $2",
    )
    .bind(doc)
    .bind(lucia)
    .fetch_one(&mut *tx)
    .await?;
    let items = review::list_items(
        &mut tx,
        &ItemQuery {
            document_id: Some(doc),
            status: Some("open".into()),
            ..ItemQuery::default()
        },
    )
    .await?;
    // by the entry's place in the file: a held record and a held reading both keep their pointer
    let held = |entry: usize| {
        let pointer = format!("\"/entry/{entry}/resource\"");
        items
            .iter()
            .any(|i| i.payload.to_string().contains(&pointer) && i.reasons.iter().any(|r| r == "identity_mismatch"))
    };
    assert_eq!(
        conditions,
        ["asthma-lucia"],
        "only Lucía's Condition is accepted on Lucía"
    );
    assert_eq!(readings, 1, "only Lucía's Observation is accepted on Lucía");
    assert!(
        held(3) && held(5),
        "Alex's Condition and Observation wait for review: {items:#?}"
    );
    Ok(())
}

/// Two Patients whose identifiers join to the same `system|value` (`("a", "b|c")` and `("a|b", "c")`)
/// keep two streams (#328 review round 5, CodeRabbit outside-diff on `identifier_of`): the second
/// file's relative is not a new version of the first file's, and each becomes its own ancestor.
#[tokio::test]
async fn identifiers_that_join_alike_keep_two_streams() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let mut ancestors_ = Vec::new();
    for (tag, died, system, value) in [("pipe-value", "1951", "a", "b|c"), ("pipe-system", "1960", "a|b", "c")] {
        let rel = Rel {
            tag: Some(tag),
            died,
            ..TOMAS
        };
        let mut file = bundle(&mut tx, &fam, "alex", Some("placeholder"), &[rel]).await?;
        file["entry"][0]["resource"]["identifier"] = json!([{"system": system, "value": value}]);
        let (doc, summary) = upload_file(&mut tx, &env, &fam, "alex", file).await?;
        assert_eq!(summary.queued, 0, "{tag}: {summary:?}");
        let stream: Option<String> =
            sqlx::query_scalar("select patient from family_source_observation where document_id = $1")
                .bind(doc)
                .fetch_one(&mut *tx)
                .await?;
        ancestors_.push(stream);
    }
    assert!(
        ancestors_[0].is_some() && ancestors_[1].is_some(),
        "both Patient identifiers must produce stream keys: {ancestors_:?}"
    );
    assert_ne!(ancestors_[0], ancestors_[1], "the two streams share a patient key");
    assert_eq!(count(&mut tx, "select count(*) from family_ancestor").await?, 2);
    Ok(())
}

/// An adoption says which parent links it drops (#328 review round 5, Gemini 4): the preview lists the
/// link that would close a cycle before the reviewer approves, and the accepted item keeps the same
/// list, which the accept answer returns. An adoption that drops nothing lists nothing.
#[tokio::test]
async fn an_adoption_shows_the_parent_links_it_drops() -> R {
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let env = Env::new().await?;
    let mut wrong = Vec::new();
    for closes in [true, false] {
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        let (alex, user) = (fam.profile("alex"), fam.user("alex"));
        upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
        let endpoint = the_shared(&mut tx, alex).await?.id;
        let plain = Rel { tag: None, ..TOMAS };
        let (doc, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex-b"), &[plain]).await?;
        let adopt = one_item(&mut tx, doc, intake::ADOPT).await?;
        let local: Uuid = adopt.payload["member_id"]
            .as_str()
            .expect("the local relative")
            .parse()?;
        let src = SrcRef::New(SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(Some(user))
        });
        let middle = family::add(
            &mut tx,
            &family::MemberIn::new(alex, "PGRFTH"),
            &src,
            "person",
            None,
            None,
        )
        .await?
        .id;
        let edge = |from: Uuid, to: Uuid| family::EdgeIn {
            profile_id: alex,
            from_member_id: from,
            to_member_id: Some(to),
            relationship: "parent_of".into(),
        };
        // the endpoint is the parent of `middle`; the local relative is `middle`'s child, which would
        // make the endpoint its own grandparent, or (the control) `middle`'s parent too
        family::add_edge(&mut tx, &edge(endpoint, middle), &src, "person", None).await?;
        let moved = if closes {
            edge(middle, local)
        } else {
            edge(local, middle)
        };
        let moved = family::add_edge(&mut tx, &moved, &src, "person", None).await?.id;
        let preview = intake::preview(&mut tx, &adopt, user, None).await?;
        let shown: Vec<Value> = preview[intake::DROPPED_EDGES].as_array().cloned().unwrap_or_default();
        let shown: Vec<&str> = shown.iter().filter_map(|e| e["id"].as_str()).collect();
        let want: Vec<String> = if closes { vec![moved.to_string()] } else { Vec::new() };
        if shown != want {
            wrong.push(format!(
                "closes {closes}: the preview showed {shown:?}, want {want:?}: {preview}"
            ));
        }
        approve(&mut tx, &adopt, user, json!({})).await?;
        let kept = review::get_item(&mut tx, adopt.id).await?.expect("the item");
        let reported = &kept.payload[intake::DROPPED_EDGES];
        if *reported != json!(want) {
            wrong.push(format!(
                "closes {closes}: the accepted item reports {reported}, want {want:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "an adoption hid the links it drops: {wrong:#?}");
    Ok(())
}

/// A note that links a file-backed relative keeps that link readable after a person restores the
/// relative by hand: the manual link supersedes the dormant file endpoint, takes its private
/// attachments, and the note's old id reads through the visible successor, as the direct family read
/// does. While no link shows the relative, the note hides it (#328 review round 14).
#[tokio::test]
async fn a_notes_relative_link_shows_again_after_a_manual_relink() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::notes::{NoteIn, add_note, get_note};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (alex, lucia, user) = (fam.profile("alex"), fam.profile("lucia"), fam.user("alex"));
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    let (linked, _) = upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia"), &[TOMAS]).await?;
    let link = one_item(&mut tx, linked, intake::LINK).await?;
    approve(&mut tx, &link, user, json!({})).await?;
    let endpoint = the_shared(&mut tx, lucia).await?.id;
    let perm = effective_permission(&mut tx, &Principal::session(user, fam.household_id), lucia).await?;
    let input = NoteIn {
        profile_id: lucia,
        kind: "note".into(),
        title: None,
        body: "A synthetic note about a relative".into(),
        author_kind: "person".into(),
        author_id: None,
        lang: None,
        attach_to: None,
        visit_id: None,
        appointment_id: None,
        relative_ids: vec![endpoint],
        effective_at: None,
        sensitivity: Vec::new(),
        quotes: Vec::new(),
        sources: Vec::new(),
    };
    let src = SrcRef::New(SrcIn::manual(Some(user)));
    let written = add_note(&mut tx, &env.blobs, &perm, &OpensEverySource, &input, &src, None, false).await?;
    assert_eq!(written.note.relative_ids, [endpoint]);
    // a private profile document on the endpoint follows the relative too (#328 review round 14)
    let (private, _) = upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia"), &[]).await?;
    family::change_documents(&mut tx, endpoint, &[private], &[], true).await?;

    retract_document_facts_as_system(&mut tx, linked, "synthetic withdrawal").await?;
    let read = get_note(&mut tx, &perm, &OpensEverySource, written.note.id, false)
        .await?
        .expect("the note");
    assert!(
        read.note.relative_ids.is_empty(),
        "positive control: a dormant endpoint stays hidden: {:?}",
        read.note.relative_ids
    );

    let source = the_shared(&mut tx, alex).await?;
    let manual = SrcRef::New(SrcIn {
        profile_id: Some(lucia),
        ..SrcIn::new("manual")
    });
    ancestors::link_descendant(&mut tx, &source, lucia, "GGRFTH", false, user, &manual).await?;
    let successor = the_shared(&mut tx, lucia).await?.id;
    assert!(successor != endpoint, "the manual link supersedes the file endpoint");
    assert_eq!(
        family::attached_documents(&mut tx, successor, &[private]).await?,
        [private],
        "the private attachment moves to the manual link"
    );
    let read = get_note(&mut tx, &perm, &OpensEverySource, written.note.id, false)
        .await?
        .expect("the note");
    assert_eq!(
        read.note.relative_ids,
        [endpoint],
        "the note's link reads through the visible successor"
    );
    let rows = family::gate::linked(&mut tx, &[endpoint, successor]).await?;
    assert!(
        rows.iter().all(|r| !r.unavailable),
        "both versions are available: {rows:?}"
    );
    Ok(())
}

/// A moved card vouches only for the relatives of the Patient it is about (design section 5.6,
/// step 0; #328 review round 14). A card that holds two Patients and no summary is about neither:
/// the tagged relative of its second Patient, who matched the first profile on import, waits for a
/// person on the profile it moves to, even where that profile's binding would publish the same
/// version at once. The same card with only that Patient is about them, and publishes, as a control.
#[tokio::test]
async fn a_moved_card_vouches_only_for_its_own_patients_relatives() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (lucia, user) = (fam.profile("lucia"), fam.user("alex"));
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    // Lucía binds the card's stream to Tomás: a later version of it there needs no review
    let (bound, _) = upload(&mut tx, &env, &fam, "lucia", Some("synthetic-card"), &[TOMAS]).await?;
    let link = one_item(&mut tx, bound, intake::LINK).await?;
    approve(&mut tx, &link, user, json!({})).await?;

    let other = json!({"resource": {
        "resourceType": "Patient", "id": "other", "name": [{"text": "Bruno Synthetic"}],
        "birthDate": "1960-02-02", "identifier": [{"system": REGISTER, "value": "synthetic-other"}]}});
    let published_on = async |tx: &mut PgConnection, doc: Uuid, profile: Uuid| -> anyhow::Result<i64> {
        Ok(
            sqlx::query_scalar("select count(*) from family_publication where document_id = $1 and profile_id = $2")
                .bind(doc)
                .bind(profile)
                .fetch_one(&mut *tx)
                .await?,
        )
    };
    for two_patients in [true, false] {
        // the card is about Alex's person, named as Alex, under the stream Lucía bound
        let mut card = bundle(&mut tx, &fam, "alex", Some("synthetic-card"), &[TOMAS]).await?;
        if two_patients {
            card["entry"].as_array_mut().expect("entries").insert(0, other.clone());
        }
        let (doc, _) = upload_file(&mut tx, &env, &fam, "alex", card).await?;
        let file_patient: bool =
            sqlx::query_scalar("select file_patient from family_source_observation where document_id = $1")
                .bind(doc)
                .fetch_one(&mut *tx)
                .await?;
        assert_eq!(file_patient, !two_patients, "what the import found");
        move_file(&mut tx, doc, lucia).await?;
        let published = published_on(&mut tx, doc, lucia).await?;
        let asked = asked_on(&mut tx, doc, lucia).await?;
        if two_patients {
            // the move asks where the relative goes, as for a stream the profile never bound
            assert!(
                published == 0 && asked == [intake::LINK],
                "the placement never vouched for the second Patient's relative: {published} {asked:?}"
            );
        } else {
            // the binding decides: the bound version publishes, or a change of it waits
            assert!(
                (published == 1 && asked.is_empty()) || (published == 0 && asked == [intake::CHANGE]),
                "positive control: the card's own Patient's relative follows Lucía's binding: {published} {asked:?}"
            );
        }
    }
    Ok(())
}

/// A shared relative's source names each relative once, and a publication names the link it was
/// accepted through (#328 review round 14): the first import's endpoint shares its source with its
/// publication, and a manual link a person made after the file left never takes the file's
/// publication over.
#[tokio::test]
async fn a_publications_source_names_its_own_endpoint_once() -> R {
    use ownhealth_core::provenance::{SrcIn, SrcRef, resolve_src};
    // each step commits on its own, as people do: the history gives one version per transaction, so
    // a relink in the import's transaction could not come after it
    let env = Env::new().await?;
    let pool = env.db.pool.clone();
    let mut tx = pool.acquire().await?;
    let fam = family(&mut tx).await?;
    let (alex, lucia, user) = (fam.profile("alex"), fam.profile("lucia"), fam.user("alex"));
    let mut step = sqlx::Connection::begin(&mut *tx).await?;
    let (first, _) = upload(&mut step, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    step.commit().await?;
    let endpoint = the_shared(&mut tx, alex).await?;
    let published = "select src_id from family_publication where document_id = $1";
    let src: String = sqlx::query_scalar(published).bind(first).fetch_one(&mut *tx).await?;
    assert_eq!(
        src, endpoint.src_id,
        "positive control: the endpoint and its publication share a source"
    );
    let facts = |r: &ownhealth_core::provenance::ResolvedSrc| -> Vec<(String, String)> {
        r.facts
            .iter()
            .filter(|f| f["table"] == "family_member")
            .map(|f| {
                (
                    f["id"].as_str().unwrap_or_default().to_string(),
                    f["status"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect()
    };
    let resolved = resolve_src(&mut tx, &src).await?.expect("the source");
    assert_eq!(
        facts(&resolved),
        [(endpoint.id.to_string(), "current".to_string())],
        "{:?}",
        resolved.facts
    );

    // Lucía's file publishes through her file endpoint; it leaves, and a person links Tomás by hand
    let mut step = sqlx::Connection::begin(&mut *tx).await?;
    let (linked, _) = upload(&mut step, &env, &fam, "lucia", Some("synthetic-lucia"), &[TOMAS]).await?;
    step.commit().await?;
    let link = one_item(&mut tx, linked, intake::LINK).await?;
    let mut step = sqlx::Connection::begin(&mut *tx).await?;
    approve(&mut step, &link, user, json!({})).await?;
    step.commit().await?;
    let file_endpoint = the_shared(&mut tx, lucia).await?.id;
    let src: String = sqlx::query_scalar(published).bind(linked).fetch_one(&mut *tx).await?;
    let mut step = sqlx::Connection::begin(&mut *tx).await?;
    retract_document_facts_as_system(&mut step, linked, "synthetic withdrawal").await?;
    step.commit().await?;
    let manual = SrcRef::New(SrcIn {
        profile_id: Some(lucia),
        ..SrcIn::new("manual")
    });
    let mut step = sqlx::Connection::begin(&mut *tx).await?;
    ancestors::link_descendant(&mut step, &endpoint, lucia, "GGRFTH", false, user, &manual).await?;
    step.commit().await?;
    let successor = the_shared(&mut tx, lucia).await?.id;
    assert!(
        successor != file_endpoint,
        "positive control: the manual link is a new row"
    );
    let resolved = resolve_src(&mut tx, &src).await?.expect("the source");
    let named: Vec<String> = facts(&resolved).into_iter().map(|(id, _)| id).collect();
    assert_eq!(
        (
            named.iter().filter(|id| **id == file_endpoint.to_string()).count(),
            named.contains(&successor.to_string())
        ),
        (1, false),
        "the publication names the link that accepted it, not {successor}: {:?}",
        resolved.facts
    );
    Ok(())
}

/// Moving a card with a failed import check preserves the failed check on the destination:
/// it does not auto-publish to a matching ancestor, keeps the check in the replacement item,
/// and does not let a destination keep-local binding bypass review.
#[tokio::test]
async fn a_moved_card_preserves_failed_import_checks() -> R {
    let onset = |file: &mut Value, age: Option<i64>| {
        let relative = &mut file["entry"][1]["resource"];
        relative["bornDate"] = json!("1881");
        let mut cond = json!({"code": {"text": "Synthetic condition"}});
        if let Some(a) = age {
            cond["onsetAge"] = json!({"value": a, "unit": "a", "system": "http://unitsofmeasure.org", "code": "a"});
        }
        relative["condition"] = json!([cond]);
    };
    let failed = |payload: &Value| {
        payload["checks"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|c| c["name"] == json!("conditions.onset_age") && c["ok"] == json!(false))
    };

    let env = Env::new().await?;
    let mut c = env.db.pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (alex, sam, lucia) = (fam.profile("alex"), fam.profile("sam"), fam.profile("lucia"));

    // Alex uploads a clean file creating the shared ancestor (died at 70, no onset age).
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let mut clean = bundle(&mut tx, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    onset(&mut clean, None);
    let (_, summary) = upload_file(&mut tx, &env, &fam, "alex", clean).await?;
    tx.commit().await?;
    assert_eq!(summary.accepted, 1, "positive control: {summary:?}");

    // Sam uploads a card with the same tagged relative whose condition onset (80) exceeds death age (70).
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let mut bad = bundle(&mut tx, &fam, "sam", Some("synthetic-sam"), &[TOMAS]).await?;
    onset(&mut bad, Some(80));
    let (doc, summary) = upload_file(&mut tx, &env, &fam, "sam", bad).await?;
    tx.commit().await?;
    assert_eq!(summary.accepted, 0, "must queue, not publish: {summary:?}");
    let item_on_sam = one_item(&mut c, doc, intake::LINK).await?;
    assert!(
        failed(&item_on_sam.payload),
        "positive control: original item carries failed check: {}",
        item_on_sam.payload
    );

    // Move the SMART Health Card to Lucía through the production `assign_document_as_system` path
    // (no binding yet, but matching normalized facts for the tagged ancestor).
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    sqlx::query("update document set mime = 'application/smart-health-card' where id = $1")
        .bind(doc)
        .execute(&mut *tx)
        .await?;
    ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &env.blobs, doc, lucia, fam.user("alex"), None).await?;
    tx.commit().await?;
    assert!(
        shared_rows(&mut c, lucia).await?.is_empty(),
        "moved card with failed check must not auto-publish on destination"
    );
    let old_status: String = sqlx::query_scalar("select status from review_item where id = $1")
        .bind(item_on_sam.id)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(old_status, "dismissed", "old pending item must be closed on move");
    let items_on_lucia: Vec<_> = open_items(&mut c, doc)
        .await?
        .into_iter()
        .filter(|i| i.profile_id == Some(lucia))
        .collect();
    assert_eq!(
        items_on_lucia.len(),
        1,
        "moved card must queue one replacement review item on destination: {items_on_lucia:?}"
    );
    assert!(
        failed(&items_on_lucia[0].payload),
        "replacement review item must preserve failed check: {}",
        items_on_lucia[0].payload
    );
    // Keep alex used so the compiler is happy.
    let _ = (alex, sam);
    Ok(())
}

/// Adopting a local relative whose file disagrees with the shared ancestor reconciles conflict
/// items so the reviewer is asked to resolve the disagreement.
#[tokio::test]
async fn an_adoption_reconciles_conflict_items() -> R {
    let env = Env::new().await?;
    let mut c = env.db.pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (alex, lucia, user) = (fam.profile("alex"), fam.profile("lucia"), fam.user("alex"));

    // Alex creates the shared ancestor Tomás (death 1951).
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (_, summary) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    tx.commit().await?;
    assert_eq!(summary.accepted, 1);
    let ancestor = the_shared(&mut c, alex).await?.ancestor_id.expect("ancestor");

    // Alex imports an untagged file with Tomás (death 1953): stored locally with an adoption suggestion.
    let mut tomas_1953 = TOMAS;
    tomas_1953.died = "1953";
    tomas_1953.tag = None;
    tomas_1953.id = "tomas-local-1953";
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (doc_adopt, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex-b"), &[tomas_1953]).await?;
    tx.commit().await?;
    let adopt = one_item(&mut c, doc_adopt, intake::ADOPT).await?;
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    approve(&mut tx, &adopt, user, json!({})).await?;
    tx.commit().await?;

    let conflicts: Vec<Uuid> = sqlx::query_scalar(
        "select id from review_item where kind = 'family_conflict' and status = 'open'
         and payload->>'ancestor_id' = $1",
    )
    .bind(ancestor.to_string())
    .fetch_all(&mut *c)
    .await?;
    assert!(
        !conflicts.is_empty(),
        "adoption introducing a conflicting death year must open a family_conflict review item"
    );
    let _ = lucia;
    Ok(())
}

/// Adding a generic restriction (`restricted: true`) to a shared relative without changing its
/// note must preserve the note while hiding the relative from readers without sensitive access;
/// explicitly clearing the note still clears it.
#[tokio::test]
async fn adding_restriction_without_changing_note_preserves_note_and_hides_relative() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));
    let mut initial = family::MemberIn::new(alex, "GGRFTH");
    initial.display_name = Some("Tomás Rivera".into());
    initial.deceased = true;
    initial.notes = Some("Keep this family note".into());
    let created = ancestors::create(
        &mut tx,
        &initial,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn::manual(Some(user))),
        "person",
        Some(user),
    )
    .await?;
    assert_eq!(family::list(&mut tx, alex, false).await?.len(), 1);
    let current = family::get(&mut tx, created.id).await?.expect("created");
    assert_eq!(current.notes.as_deref(), Some("Keep this family note"));

    let mut restrict_only = initial.clone();
    restrict_only.restricted = true;
    let changed = ancestors::correct(&mut tx, &current, &restrict_only, user).await?;
    assert!(
        changed.is_some(),
        "restriction-only correction must write an authored change"
    );

    assert!(
        family::list(&mut tx, alex, false).await?.is_empty(),
        "restricted shared relative must be hidden without sensitive access"
    );
    let after = family::get(&mut tx, created.id).await?.expect("visible with sensitive");
    assert_eq!(
        after.notes.as_deref(),
        Some("Keep this family note"),
        "adding restriction without changing note must not clear the note"
    );

    // Explicitly clearing the note still clears it.
    let mut clear_note = restrict_only.clone();
    clear_note.notes = None;
    ancestors::correct(&mut tx, &after, &clear_note, user).await?;
    let cleared = family::get(&mut tx, created.id).await?.expect("visible with sensitive");
    assert_eq!(cleared.notes, None, "explicitly clearing the note must clear it");
    assert!(
        family::list(&mut tx, alex, false).await?.is_empty(),
        "relative remains hidden without sensitive access after clearing note"
    );
    Ok(())
}

/// Switching from a normal comparison preview to blind restoration (because the last visible
/// endpoint on another profile was unlinked between preview and accept) must invalidate the
/// approval digest (409) while keeping `keep_digest` independent of preview mode.
#[tokio::test]
async fn normal_preview_digest_is_rejected_when_accept_switches_to_blind_restoration() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (alex, lucia, user) = (fam.profile("alex"), fam.profile("lucia"), fam.user("alex"));
    let (first, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    let ancestor = the_shared(&mut tx, alex).await?.ancestor_id.expect("shared");
    // Lucía also links to Tomás so Alex can still see the authored ancestor after retracting his file.
    let (lucia_doc, _) = upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia"), &[TOMAS]).await?;
    let link = one_item(&mut tx, lucia_doc, intake::LINK).await?;
    approve(&mut tx, &link, user, json!({})).await?;
    let lucia_row = the_shared(&mut tx, lucia).await?;

    // Write an authored note on Tomás, then retract Alex's document so Alex's endpoint is dormant.
    shared::lock_history(&mut tx, fam.household_id).await?;
    ancestors::lock(&mut tx, &[ancestor]).await?;
    shared::author(
        &mut tx,
        ancestor,
        &shared::ChangeSet {
            actor: Some(user),
            reason: Some("synthetic correction"),
            ..shared::ChangeSet::default()
        },
        &[(resolve::Unit::Notes, resolve::Op::Set(json!("authored note")))],
    )
    .await?;
    retract_document_facts_as_system(&mut tx, first, "synthetic withdrawal").await?;
    assert!(shared_rows(&mut tx, alex).await?.is_empty());

    // Alex re-uploads the same version -> normal comparison preview while Lucía still holds Tomás.
    let (reupload, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    let item = one_item(&mut tx, reupload, intake::CHANGE).await?;
    let normal_preview = intake::preview(&mut tx, &item, user, None).await?;
    assert!(
        normal_preview.get("restores").is_none(),
        "expected normal comparison preview: {normal_preview}"
    );
    let normal_digest = Uuid::parse_str(
        normal_preview["digest"]
            .as_str()
            .expect("normal preview must include a string digest"),
    )
    .expect("normal preview digest must be a valid UUID");
    let normal_keep_digest = Uuid::parse_str(
        normal_preview["keep_digest"]
            .as_str()
            .expect("normal preview must include a string keep_digest"),
    )
    .expect("normal preview keep_digest must be a valid UUID");

    // Lucía unlinks the last visible endpoint.
    family::retract(&mut tx, lucia_row.id, "synthetic unlink").await?;
    assert!(shared_rows(&mut tx, lucia).await?.is_empty());

    // Submitting the normal preview's digest must now fail with 409 (Lifecycle).
    let refused = try_accept(
        &mut tx,
        item.id,
        user,
        json!({"digest_seen": normal_digest.to_string()}),
    )
    .await?;
    assert!(
        matches!(refused, Some(Error::Lifecycle(_))),
        "normal preview digest must be rejected when accept switches to blind restoration: {refused:?}"
    );

    // A fresh preview now offers blind restoration with a new digest, while keep_digest stays unchanged.
    let restore_preview = intake::preview(&mut tx, &item, user, None).await?;
    assert_eq!(restore_preview["restores"], json!(true), "{restore_preview}");
    let restore_digest = Uuid::parse_str(
        restore_preview["digest"]
            .as_str()
            .expect("restore preview must include a string digest"),
    )
    .expect("restore preview digest must be a valid UUID");
    let restore_keep_digest = Uuid::parse_str(
        restore_preview["keep_digest"]
            .as_str()
            .expect("restore preview must include a string keep_digest"),
    )
    .expect("restore preview keep_digest must be a valid UUID");
    assert_ne!(
        restore_digest, normal_digest,
        "blind restoration digest must differ from normal preview digest"
    );
    assert_eq!(
        restore_keep_digest, normal_keep_digest,
        "keep_digest must stay independent of preview mode"
    );

    // Approving with the fresh blind-restoration digest succeeds and preserves the authored note.
    let edits = json!({"digest_seen": restore_preview["digest"]});
    review::accept(&mut tx, item.id, user, Some(&edits)).await?;
    let restored = the_shared(&mut tx, alex).await?;
    assert_eq!(restored.notes.as_deref(), Some("authored note"));
    Ok(())
}

/// Moving a card with a pending relative to a profile already bound to the same accepted version
/// must ask again (`family_change`) on the new profile rather than silently auto-publishing.
#[tokio::test]
async fn moving_pending_card_to_bound_profile_asks_again() -> R {
    let env = Env::new().await?;
    let mut c = env.db.pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (alex, lucia, user) = (fam.profile("alex"), fam.profile("lucia"), fam.user("alex"));

    // Alex uploads v1 of a stream -> creates ancestor and binds Alex's profile to it.
    let v1 = Rel {
        version: Some("1"),
        ..TOMAS
    };
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (alex_doc, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[v1]).await?;
    tx.commit().await?;
    let alex_shared = the_shared(&mut c, alex).await?;
    let ancestor = alex_shared.ancestor_id.expect("ancestor");

    // Author a correction on Tomás (death 1955) so Lucía's upload of the same v1 (death 1951)
    // disagrees with the ancestor's current facts and stays pending as `family_link` on Lucía,
    // while keeping Alex's binding and accepted `v1` version_key intact.
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    shared::lock_history(&mut tx, fam.household_id).await?;
    ancestors::lock(&mut tx, &[ancestor]).await?;
    shared::author(
        &mut tx,
        ancestor,
        &shared::ChangeSet {
            actor: Some(user),
            reason: Some("synthetic correction"),
            ..shared::ChangeSet::default()
        },
        &[(
            resolve::Unit::Death,
            resolve::Op::Set(json!({"date": "1955", "precision": "year"})),
        )],
    )
    .await?;
    tx.commit().await?;

    // Lucía uploads a card with the SAME issuer Patient identifier ("synthetic-alex") and version
    // while keeping Lucía's demographics matched to her upload profile -> same version key, pending on Lucía.
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (lucia_doc, _) = upload(&mut tx, &env, &fam, "lucia", Some("synthetic-alex"), &[v1]).await?;
    tx.commit().await?;
    let pending_item = one_item(&mut c, lucia_doc, intake::LINK).await?;
    assert_eq!(pending_item.profile_id, Some(lucia));

    let alex_vk: Vec<u8> =
        sqlx::query_scalar("select version_key from family_source_observation where document_id = $1")
            .bind(alex_doc)
            .fetch_one(&mut *c)
            .await?;
    let lucia_vk: Vec<u8> =
        sqlx::query_scalar("select version_key from family_source_observation where document_id = $1")
            .bind(lucia_doc)
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(
        alex_vk, lucia_vk,
        "positive control: both observations must share the same version key"
    );
    let bound_ancestor: Option<Uuid> = sqlx::query_scalar(
        "select ancestor_id from family_source_binding where profile_id = $1 and retired_at is null",
    )
    .bind(alex)
    .fetch_optional(&mut *c)
    .await?
    .flatten();
    assert_eq!(
        bound_ancestor,
        Some(ancestor),
        "positive control: Alex must hold the stream binding before the move"
    );

    // Move Lucía's pending SMART Health Card to Alex through the production `assign_document_as_system` path.
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    sqlx::query("update document set mime = 'application/smart-health-card' where id = $1")
        .bind(lucia_doc)
        .execute(&mut *tx)
        .await?;
    ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &env.blobs, lucia_doc, alex, user, None).await?;
    tx.commit().await?;

    let old_status: String = sqlx::query_scalar("select status from review_item where id = $1")
        .bind(pending_item.id)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(old_status, "dismissed", "production move must dismiss old pending item");

    let on_alex = asked_on(&mut c, lucia_doc, alex).await?;
    assert_eq!(
        on_alex,
        vec![intake::CHANGE.to_string()],
        "pending relative moved to already-bound profile must ask family_change: {on_alex:?}"
    );
    let pubs_on_alex: i64 =
        sqlx::query_scalar("select count(*) from family_publication where document_id = $1 and profile_id = $2")
            .bind(lucia_doc)
            .bind(alex)
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(
        pubs_on_alex, 0,
        "moved document must have no automatic publication on Alex before approval"
    );
    Ok(())
}

/// Creation source on authored facts is preserved on the originating profile and omitted
/// (`Restricted`) on another profile that later links to the ancestor.
#[tokio::test]
async fn creation_source_is_cited_on_originating_profile_and_omitted_on_other_profiles() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (alex, lucia, user) = (fam.profile("alex"), fam.profile("lucia"), fam.user("alex"));

    let mut initial = family::MemberIn::new(alex, "GGRFTH");
    initial.display_name = Some("Tomás Rivera".into());
    initial.deceased = true;
    initial.notes = Some("Typed on Alex".into());
    let created = ancestors::create(
        &mut tx,
        &initial,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn::manual(Some(user))),
        "person",
        Some(user),
    )
    .await?;
    let on_alex = family::get(&mut tx, created.id).await?.expect("alex row");
    assert_eq!(
        on_alex.citation(),
        Some(created.src_id.as_str()),
        "originating profile must cite its creation source"
    );

    // Link the same ancestor on Lucía's profile with Lucía's own manual source.
    ancestors::link_descendant(
        &mut tx,
        &on_alex,
        lucia,
        "GGRFTH",
        false,
        user,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn::manual(Some(user))),
    )
    .await?;
    let on_lucia = the_shared(&mut tx, lucia).await?;
    assert_eq!(
        on_lucia.citation(),
        None,
        "other profile must not cite its own link source for facts authored on Alex"
    );
    Ok(())
}

/// An explicitly unlinked file endpoint stays excluded at a history version captured during the
/// unlinked gap even after a later relink, while a version captured before the unlink stays visible.
#[tokio::test]
async fn unlinked_endpoint_is_excluded_at_gap_cutoff_even_after_relink() -> R {
    let env = Env::new().await?;
    let mut c = env.db.pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (alex, lucia, user) = (fam.profile("alex"), fam.profile("lucia"), fam.user("alex"));

    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    tx.commit().await?;
    let first_link = the_shared(&mut c, alex).await?;

    // Lucía also holds Tomás so Alex can be relinked from a visible link.
    ancestors::link_descendant(
        &mut c,
        &first_link,
        lucia,
        "GGRFTH",
        false,
        user,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn::manual(Some(user))),
    )
    .await?;
    let lucia_link = the_shared(&mut c, lucia).await?;
    let before_unlink = shared::capture(&mut c, fam.household_id).await?;

    // Unlink Alex's file endpoint without retracting the document, then capture the gap version.
    family::retract(&mut c, first_link.id, "synthetic unlink").await?;
    let during_gap = shared::capture(&mut c, fam.household_id).await?;

    // Relink Alex to the same ancestor.
    ancestors::link_descendant(
        &mut c,
        &lucia_link,
        alex,
        "GGRFTH",
        false,
        user,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn::manual(Some(user))),
    )
    .await?;
    let relinked = the_shared(&mut c, alex).await?;
    assert_eq!(
        relinked.ancestor_id, first_link.ancestor_id,
        "Alex must have a visible endpoint for the same ancestor after relinking"
    );
    assert_ne!(
        relinked.id, first_link.id,
        "relinking must create a successor endpoint rather than reviving the old row id"
    );

    assert!(
        shared::link_visible_at(&mut c, first_link.id, before_unlink).await?,
        "endpoint must remain visible at a version captured before the unlink"
    );
    assert!(
        !shared::link_visible_at(&mut c, first_link.id, during_gap).await?,
        "unlinked endpoint must stay excluded at a version captured during the gap after relink"
    );
    Ok(())
}

/// Choosing "Keep current" on a review item must not cite the incoming file as the sole source of
/// a value it did not state, while "Take it" continues to cite the selected file support.
#[tokio::test]
async fn keep_current_does_not_cite_incoming_file_while_take_does() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));

    let v1 = Rel {
        version: Some("1"),
        died: "1951",
        ..TOMAS
    };
    upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[v1]).await?;

    // Upload v2 with a different death year; reviewer chooses "keep" so 1951 stays.
    let v2 = Rel {
        version: Some("2"),
        died: "1952",
        ..TOMAS
    };
    let (d2, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[v2]).await?;
    let item2 = one_item(&mut tx, d2, intake::CHANGE).await?;
    approve(&mut tx, &item2, user, json!({"choices": {"death": "keep"}})).await?;
    let after_keep = the_shared(&mut tx, alex).await?;
    assert_eq!(after_keep.death_date.as_deref(), Some("1951"));
    assert_eq!(
        after_keep.citation(),
        None,
        "kept value must not be cited to the incoming v2 file"
    );

    // Upload v3 and choose "take" -> must cite v3's file source.
    let v3 = Rel {
        version: Some("3"),
        died: "1953",
        ..TOMAS
    };
    let (d3, _) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[v3]).await?;
    let item3 = one_item(&mut tx, d3, intake::CHANGE).await?;
    approve(&mut tx, &item3, user, json!({"choices": {"death": "take"}})).await?;
    let after_take = the_shared(&mut tx, alex).await?;
    assert_eq!(after_take.death_date.as_deref(), Some("1953"));
    let v3_src: String =
        sqlx::query_scalar("select src_id from family_publication where document_id = $1 and profile_id = $2")
            .bind(d3)
            .bind(alex)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(
        after_take.citation(),
        Some(v3_src.as_str()),
        "taking v3 must cite v3's file support"
    );
    Ok(())
}

/// R1 regression test: Alex's file gives shared relative Tomás the note "Synthetic file note".
/// Sending a correction with only `restricted: true` plus `shared_revision` must keep the file
/// note while marking the relative sensitive.
#[tokio::test]
async fn review_repro_marking_restricted_keeps_file_notes() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));

    let mut file = bundle(&mut tx, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    for entry in file["entry"].as_array_mut().expect("entries") {
        if entry["resource"]["resourceType"] == json!("FamilyMemberHistory") {
            entry["resource"]["note"] = json!([{"text": "Synthetic file note"}]);
        }
    }
    let (_, summary) = upload_file(&mut tx, &env, &fam, "alex", file).await?;
    assert_eq!(summary.accepted, 1, "positive control: {summary:?}");
    assert_eq!(
        family::list(&mut tx, alex, false).await?.len(),
        1,
        "positive control: Tomás starts non-sensitive"
    );
    let current = the_shared(&mut tx, alex).await?;
    assert_eq!(current.notes.as_deref(), Some("Synthetic file note"));
    assert!(current.ancestor_revision.is_some(), "shared_revision must be set");

    let mut restrict_only = family::MemberIn::new(alex, &current.relationship);
    restrict_only.display_name = current.display_name.clone();
    restrict_only.sex_at_birth = current.sex_at_birth.clone();
    restrict_only.born_year = current.born_year;
    restrict_only.born_date = current.born_date.clone();
    restrict_only.born_precision = current.born_precision;
    restrict_only.born_place = current.born_place.clone();
    restrict_only.deceased = current.deceased;
    restrict_only.death_age = current.death_age;
    restrict_only.death_date = current.death_date.clone();
    restrict_only.death_precision = current.death_precision;
    restrict_only.death_place = current.death_place.clone();
    restrict_only.notes = current.notes.clone();
    restrict_only.conditions = current.conditions.to_vec();
    restrict_only.sensitivity = current.sensitivity.clone();
    restrict_only.restricted = true;
    let changed = ancestors::correct(&mut tx, &current, &restrict_only, user).await?;
    assert!(changed.is_some(), "restriction-only correction must write a change set");

    assert!(
        family::list(&mut tx, alex, false).await?.is_empty(),
        "marking restricted must hide Tomás from readers without sensitive access"
    );
    let after = family::get(&mut tx, current.id).await?.expect("visible with sensitive");
    assert!(after.is_sensitive(), "Tomás must now be sensitive");
    assert_eq!(
        after.notes.as_deref(),
        Some("Synthetic file note"),
        "marking restricted must preserve the file note"
    );
    Ok(())
}

/// R2 regression test: adopting a restricted local relative into a non-sensitive shared ancestor
/// must mark the preview `restricts_access: true` and make the shared ancestor sensitive so readers
/// without `read:sensitive` cannot see it.
#[tokio::test]
async fn adopting_restricted_local_relative_marks_shared_ancestor_sensitive() -> R {
    let env = Env::new().await?;
    let mut c = env.db.pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));

    // Alex uploads a clean tagged file creating non-sensitive shared ancestor Tomás.
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (_, summary) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    tx.commit().await?;
    assert_eq!(summary.accepted, 1);
    assert_eq!(
        family::list(&mut c, alex, false).await?.len(),
        1,
        "positive control: shared Tomás starts visible without sensitive access"
    );

    // Alex imports an untagged file with Tomás marked restricted via family::mark_restricted ->
    // stored locally with an adoption suggestion through the normal FHIR import path.
    let mut local_tomas = TOMAS;
    local_tomas.tag = None;
    local_tomas.id = "tomas-local-restricted";
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let mut file = bundle(&mut tx, &fam, "alex", Some("synthetic-alex-b"), &[local_tomas]).await?;
    file["id"] = json!(Uuid::new_v4().to_string());
    family::mark_restricted(&mut file["entry"][1]["resource"]);
    let data = serde_json::to_vec(&file)?;
    let doc_adopt = store_doc(&mut tx, &env.blobs, &fam, "alex", &data, "relatives.json", JSON).await?;
    import_fhir(&mut tx, &env.blobs, doc_adopt).await?;
    tx.commit().await?;
    let adopt = one_item(&mut c, doc_adopt, intake::ADOPT).await?;
    let local_id = Uuid::parse_str(
        adopt.payload["member_id"]
            .as_str()
            .expect("adopt item must name local member_id"),
    )?;
    let local_row = family::get(&mut c, local_id).await?.expect("local row");
    assert!(
        local_row.restricted && local_row.sensitivity.is_empty(),
        "positive control: imported local row carries the generic restriction"
    );

    let preview = intake::preview(&mut c, &adopt, user, None).await?;
    assert_eq!(
        preview["restricts_access"],
        json!(true),
        "adopting a restricted local relative into a non-sensitive ancestor must warn restricts_access: {preview}"
    );

    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    approve(&mut tx, &adopt, user, json!({})).await?;
    tx.commit().await?;

    assert!(
        family::list(&mut c, alex, false).await?.is_empty(),
        "adopted shared ancestor must be hidden from readers without sensitive access"
    );
    let after = the_shared(&mut c, alex).await?;
    assert!(after.is_sensitive(), "adopted shared ancestor must be marked sensitive");
    Ok(())
}

/// Adopting a restricted local relative writes a permanent authored `Unit::Restricted` change,
/// so a non-editor must be refused even when the target shared ancestor is already sensitive
/// through another profile's file.
#[tokio::test]
async fn non_editor_cannot_adopt_restricted_local_relative_into_file_sensitive_ancestor() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = own_family(&mut tx).await?;
    let (lucia, alex, sam) = (fam.profile("lucia"), fam.user("alex"), fam.user("sam"));

    // Sam, a guardian of Lucía, reads Alex's records (including sensitive files) too, so Sam sees
    // the shared relative and can open Alex's sensitive file, while not being an editor of it.
    // Alex's sensitive file creates Tomás, so before.sensitive is true purely from Alex's file
    // (no authored restriction yet), then Alex links Tomás onto Lucía.
    let all = ownhealth_core::access::all_scopes();
    ownhealth_core::access::set_grant(
        &mut tx,
        sam,
        fam.profile("alex"),
        "caregiver",
        Some(&all),
        Some(alex),
        None,
    )
    .await?;
    sensitive_upload(&mut tx, &env, &fam, "alex", "synthetic-alex", &[TOMAS]).await?;
    let (linked, _) = upload(&mut tx, &env, &fam, "lucia", Some("synthetic-lucia"), &[TOMAS]).await?;
    let link = one_item(&mut tx, linked, intake::LINK).await?;
    approve(&mut tx, &link, alex, json!({})).await?;
    let before = the_shared(&mut tx, lucia).await?;
    let ancestor = before.ancestor_id.expect("shared");
    assert!(!ancestors::can_edit(&mut tx, ancestor, sam).await?, "Sam is no editor");
    assert!(
        before.is_sensitive(),
        "positive control: ancestor is sensitive via Alex's file"
    );
    assert!(!before.restricted, "positive control: no authored restriction yet");

    // An untagged, R-tagged file with the same facts arrives on Lucía's profile -> stored locally
    // as restricted with an adoption suggestion targeting the already-sensitive ancestor.
    let mut local_tomas = TOMAS;
    local_tomas.tag = None;
    local_tomas.id = "tomas-local-restricted-non-editor";
    let mut file = bundle(&mut tx, &fam, "lucia", Some("synthetic-lucia-r"), &[local_tomas]).await?;
    file["id"] = json!(Uuid::new_v4().to_string());
    family::mark_restricted(&mut file["entry"][1]["resource"]);
    let data = serde_json::to_vec(&file)?;
    let doc_adopt = store_doc(&mut tx, &env.blobs, &fam, "lucia", &data, "relatives.json", JSON).await?;
    import_fhir(&mut tx, &env.blobs, doc_adopt).await?;
    let adopt = one_item(&mut tx, doc_adopt, intake::ADOPT).await?;

    // Sam (not an editor) must be refused because adoption would author Unit::Restricted.
    let digest = intake::preview(&mut tx, &adopt, sam, None).await?["digest"].clone();
    let refused = try_accept(&mut tx, adopt.id, sam, json!({"digest_seen": digest})).await?;
    let editor_only = intake::phrases()["editor_only"]
        .as_str()
        .expect("editor_only phrase")
        .to_string();
    assert!(
        matches!(&refused, Some(Error::AccessDenied { message, .. }) if message == &editor_only),
        "expected EDITOR_ONLY AccessDenied, got {refused:?}"
    );
    let authored_restricted: i64 = sqlx::query_scalar(
        "select count(*) from family_authored_change where ancestor_id = $1 and unit = 'restricted'",
    )
    .bind(ancestor)
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(authored_restricted, 0, "non-editor must not author Unit::Restricted");

    // Positive control: Alex (the editor) can adopt it and author the restriction.
    approve(&mut tx, &adopt, alex, json!({})).await?;
    let authored_restricted: i64 = sqlx::query_scalar(
        "select count(*) from family_authored_change where ancestor_id = $1 and unit = 'restricted'",
    )
    .bind(ancestor)
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(authored_restricted, 1, "editor adoption authors Unit::Restricted");
    Ok(())
}

/// CodeRabbit 4939617718: a restriction-only correction (`restricted: true` with no other fact
/// change) on a shared relative that is already sensitive through a file must still author
/// `Unit::Restricted`, so retracting that file does not expose a manual link to `read:records`-only
/// readers.
#[tokio::test]
async fn restriction_only_correction_on_file_sensitive_relative_survives_file_retraction() -> R {
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let env = Env::new().await?;
    let mut c = env.db.pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (alex, lucia, user) = (fam.profile("alex"), fam.profile("lucia"), fam.user("alex"));

    // Alex's sensitive file creates shared Tomás, making the ancestor sensitive purely via the file.
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (doc_sens, _) = sensitive_upload(&mut tx, &env, &fam, "alex", "synthetic-alex", &[TOMAS]).await?;
    tx.commit().await?;

    // Alex adds a manual link for Tomás on Lucía's profile.
    let shared = the_shared(&mut c, alex).await?;
    let src = SrcRef::New(SrcIn {
        profile_id: Some(lucia),
        ..SrcIn::manual(Some(user))
    });
    ancestors::link_descendant(&mut c, &shared, lucia, "GGRFTH", true, user, &src).await?;
    assert_eq!(family::list(&mut c, lucia, true).await?.len(), 1);
    assert!(
        family::list(&mut c, lucia, false).await?.is_empty(),
        "positive control: hidden from ordinary readers while Alex's sensitive file backs it"
    );

    // Alex submits a restriction-only correction on Lucía's manual link (same facts, restricted: true).
    let current = the_shared(&mut c, lucia).await?;
    let mut input = family::MemberIn::new(lucia, &current.relationship);
    input.display_name = current.display_name.clone();
    input.sex_at_birth = current.sex_at_birth.clone();
    input.born_year = current.born_year;
    input.born_date = current.born_date.clone();
    input.born_precision = current.born_precision;
    input.born_place = current.born_place.clone();
    input.deceased = true;
    input.death_age = current.death_age;
    input.death_date = current.death_date.clone();
    input.death_precision = current.death_precision;
    input.death_place = current.death_place.clone();
    input.notes = current.notes.clone();
    input.conditions = current.conditions.to_vec();
    input.sensitivity = current.sensitivity.clone();
    input.restricted = true;
    let change_set = ancestors::correct(&mut c, &current, &input, user).await?;
    assert!(
        change_set.is_some(),
        "restriction-only correction must author Unit::Restricted even when already file-sensitive"
    );

    // Retract Alex's sensitive file: Lucía's manual link stays alive and must remain hidden from
    // readers without sensitive access.
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    retract_document_facts_as_system(&mut tx, doc_sens, "synthetic withdrawal").await?;
    tx.commit().await?;

    assert_eq!(
        family::list(&mut c, lucia, true).await?.len(),
        1,
        "positive control: Lucía's manual link remains visible with sensitive access"
    );
    assert!(
        family::list(&mut c, lucia, false).await?.is_empty(),
        "restricted relative must stay hidden from read:records-only readers after file retraction"
    );
    Ok(())
}

/// CodeRabbit review 6365490176 (architecture): `import.pdf` does not replay a SMART Health Card's
/// signed bundles, so moving an SHC that supplied any non-family clinical record (or non-family
/// open review item) must be refused with nothing retracted or dismissed on the source profile;
/// an SHC whose sole contribution is shared family data still moves.
#[tokio::test]
async fn a_smart_health_card_with_clinical_records_refuses_to_move_while_family_only_moves() -> R {
    const SHC_REFUSAL: &str = "this SMART Health Card added records or has items waiting for review that would be lost, so it cannot move to another profile; retract it and import it on the right profile";
    let env = Env::new().await?;
    let mut c = env.db.pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (sam, lucia, user) = (fam.profile("sam"), fam.profile("lucia"), fam.user("alex"));

    // 1. An SHC carrying both published Tomás and a current `Condition` record on Alex must refuse
    //    to move, keeping the record current and `shared_rows(alex).len() == 1`.
    let alex = fam.profile("alex");
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (doc_published_mixed, _) = sensitive_upload(&mut tx, &env, &fam, "alex", "synthetic-alex", &[TOMAS]).await?;
    sqlx::query("update document set mime = 'application/smart-health-card' where id = $1")
        .bind(doc_published_mixed)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    assert_eq!(shared_rows(&mut c, alex).await?.len(), 1);

    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let refused_pub =
        ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &env.blobs, doc_published_mixed, lucia, user, None)
            .await;
    tx.commit().await?;
    assert!(
        matches!(&refused_pub, Err(Error::Review(m)) if m == SHC_REFUSAL),
        "SHC with published relative and clinical record must refuse to move: {refused_pub:?}"
    );
    assert_eq!(
        shared_rows(&mut c, alex).await?.len(),
        1,
        "refused SHC must keep published Tomás intact on Alex"
    );

    // 2. An SHC carrying both an open `family_link` item and a current `Condition` record on Sam
    //    must refuse to move, leaving the record current and the `family_link` item still open.
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (doc_mixed, _) = sensitive_upload(&mut tx, &env, &fam, "sam", "synthetic-sam-mixed", &[TOMAS]).await?;
    sqlx::query("update document set mime = 'application/smart-health-card' where id = $1")
        .bind(doc_mixed)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mixed_link = one_item(&mut c, doc_mixed, intake::LINK).await?;

    let conds_before: i64 = sqlx::query_scalar(
        "select count(*) from condition f join src s on s.id = f.src_id \
         where s.document_id = $1 and f.status = 'current'",
    )
    .bind(doc_mixed)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(
        conds_before, 1,
        "positive control: SHC created a current Condition record"
    );

    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let refused =
        ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &env.blobs, doc_mixed, lucia, user, None).await;
    tx.commit().await?;
    assert!(
        matches!(&refused, Err(Error::Review(m)) if m == SHC_REFUSAL),
        "SHC with clinical records must refuse to move with expected wording: {refused:?}"
    );
    let owner_after: Option<Uuid> = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc_mixed)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(owner_after, Some(sam), "refused SHC must stay on source profile");
    let conds_after: i64 = sqlx::query_scalar(
        "select count(*) from condition f join src s on s.id = f.src_id \
         where s.document_id = $1 and f.status = 'current'",
    )
    .bind(doc_mixed)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(conds_after, 1, "refused SHC must not retract its clinical records");
    let link_status_after: String = sqlx::query_scalar("select status from review_item where id = $1")
        .bind(mixed_link.id)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(
        link_status_after, "open",
        "refused SHC must leave its family_link item open"
    );

    // 2. An SHC with mime `text/plain` and `flags.shc` set whose only content is an open
    //    `fhir_unmapped` item must also refuse to move (exercises `flags ? 'shc'` and
    //    `has_non_family_open`), leaving the item open on the source profile.
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let doc_text_shc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        b"shc:/synthetic-text-card",
        "card.txt",
        "text/plain",
    )
    .await?;
    sqlx::query("update document set flags = flags || jsonb_build_object('shc', '[{\"jws\":\"synthetic\"}]'::jsonb) where id = $1")
        .bind(doc_text_shc)
        .execute(&mut *tx)
        .await?;
    let unmapped_id = review::create_item(
        &mut tx,
        &review::ReviewItemIn {
            kind: "fhir_unmapped".into(),
            household_id: Some(fam.household_id),
            profile_id: Some(alex),
            payload: json!({"resource_type": "CarePlan"}),
            reasons: vec!["unmapped".into()],
            document_id: Some(doc_text_shc),
            candidate_row_id: None,
            observation_id: None,
            ref_table: None,
            ref_id: None,
            row_conf: None,
            proposed_by_token: None,
            context_documents: None,
            context_src_ids: None,
        },
    )
    .await?;
    tx.commit().await?;

    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let refused_text =
        ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &env.blobs, doc_text_shc, lucia, user, None).await;
    tx.commit().await?;
    assert!(
        matches!(&refused_text, Err(Error::Review(m)) if m == SHC_REFUSAL),
        "text/plain SHC with open fhir_unmapped item must refuse to move: {refused_text:?}"
    );
    let text_owner: Option<Uuid> = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc_text_shc)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(
        text_owner,
        Some(alex),
        "refused text/plain SHC must stay on source profile"
    );
    let unmapped_status: String = sqlx::query_scalar("select status from review_item where id = $1")
        .bind(unmapped_id)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(
        unmapped_status, "open",
        "refused text/plain SHC must leave its fhir_unmapped item open"
    );

    // 4. Positive control: an SHC whose only contribution is shared family data (channel = `shc`)
    //    still moves without queuing `import.pdf`.
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (doc_family_only, _) = upload(&mut tx, &env, &fam, "sam", Some("synthetic-sam"), &[TOMAS]).await?;
    sqlx::query("update document set mime = 'application/smart-health-card' where id = $1")
        .bind(doc_family_only)
        .execute(&mut *tx)
        .await?;
    sqlx::query("update document_source set channel = 'shc' where document_id = $1")
        .bind(doc_family_only)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let item_on_sam = one_item(&mut c, doc_family_only, intake::LINK).await?;

    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let moved_job =
        ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &env.blobs, doc_family_only, lucia, user, None)
            .await?;
    tx.commit().await?;
    assert_eq!(moved_job, None, "family-only SHC move must not queue import.pdf");

    let moved_owner: Option<Uuid> = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc_family_only)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(
        moved_owner,
        Some(lucia),
        "family-only SHC must move to destination profile"
    );
    let old_status: String = sqlx::query_scalar("select status from review_item where id = $1")
        .bind(item_on_sam.id)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(old_status, "dismissed", "old pending item must be dismissed on move");
    let items_on_lucia: Vec<_> = open_items(&mut c, doc_family_only)
        .await?
        .into_iter()
        .filter(|i| i.profile_id == Some(lucia))
        .collect();
    assert_eq!(
        items_on_lucia.len(),
        1,
        "family-only SHC must reroute its shared family observation to destination: {items_on_lucia:?}"
    );
    Ok(())
}

/// CodeRabbit r4942544727 (CR1): moving a family-only SMART Health Card must not queue `import.pdf`.
/// A worker pass between A->B and B->A must create no `pending_document` item, and the move back
/// B->A must succeed.
#[tokio::test]
async fn a_family_only_shc_moves_back_and_forth_without_queuing_import_pdf() -> R {
    let env = Env::new().await?;
    let mut c = env.db.pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (sam, lucia, user) = (fam.profile("sam"), fam.profile("lucia"), fam.user("alex"));

    // Seed shared Tomás on Alex, then upload a family-only SHC on Sam.
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (_, summary) = upload(&mut tx, &env, &fam, "alex", Some("synthetic-alex"), &[TOMAS]).await?;
    tx.commit().await?;
    assert_eq!(summary.accepted, 1);

    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (doc, _) = upload(&mut tx, &env, &fam, "sam", Some("synthetic-sam-roundtrip"), &[TOMAS]).await?;
    sqlx::query("update document set mime = 'application/smart-health-card' where id = $1")
        .bind(doc)
        .execute(&mut *tx)
        .await?;
    sqlx::query("update document_source set channel = 'shc' where document_id = $1")
        .bind(doc)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    // Move A (sam) -> B (lucia).
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let job_ab = ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &env.blobs, doc, lucia, user, None).await?;
    tx.commit().await?;
    assert_eq!(job_ab, None, "family-only SHC move A->B must not queue import.pdf");

    // Run a worker pass for `import.pdf` between the moves.
    ownhealth_ingest_pdf::register();
    let ctx = ownhealth_core::jobs::JobContext {
        pool: env.db.pool.clone(),
        settings: std::sync::Arc::new(env.db.settings(env.dir.path())?),
        blobs: env.blobs.clone(),
        worker_id: "test".into(),
    };
    let kinds = ["import.pdf".to_string()];
    while ownhealth_core::jobs::run_one(&ctx, "core", Some(&kinds))
        .await?
        .is_some()
    {}

    let pending_docs: i64 = sqlx::query_scalar(
        "select count(*) from review_item where document_id = $1 and kind = 'pending_document' and status = 'open'",
    )
    .bind(doc)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(
        pending_docs, 0,
        "moving a family-only SHC must not leave an open pending_document item after worker pass"
    );

    // Move B (lucia) -> A (sam) must succeed.
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let job_ba = ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &env.blobs, doc, sam, user, None).await?;
    tx.commit().await?;
    assert_eq!(job_ba, None, "family-only SHC move B->A must not queue import.pdf");
    let owner_back: Option<Uuid> = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(owner_back, Some(sam), "family-only SHC must move back to Sam");
    Ok(())
}

/// Round 8 item 1: a document that arrived through both `upload` and `shc` channels (e.g. a photo
/// first uploaded normally and later scanned as a card) with nothing kept must still queue
/// `import.pdf` on move so the photo is read again on the destination profile.
#[tokio::test]
async fn a_photo_with_upload_and_shc_channels_still_queues_import_pdf_on_move() -> R {
    let env = Env::new().await?;
    let mut c = env.db.pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (lucia, user) = (fam.profile("lucia"), fam.user("alex"));

    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        b"synthetic-photo-bytes",
        "photo.png",
        "image/png",
    )
    .await?;
    sqlx::query(
        "update document set flags = flags || jsonb_build_object('shc', '[{\"jws\":\"synthetic\"}]'::jsonb) where id = $1",
    )
    .bind(doc)
    .execute(&mut *tx)
    .await?;
    sqlx::query("insert into document_source (document_id, channel) values ($1, 'shc')")
        .bind(doc)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let job = ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &env.blobs, doc, lucia, user, None).await?;
    tx.commit().await?;
    assert!(
        job.is_some(),
        "document with {{upload, shc}} channels must still queue import.pdf on move"
    );
    let queued: i64 =
        sqlx::query_scalar("select count(*) from job where kind = 'import.pdf' and payload->>'document_id' = $1")
            .bind(doc.to_string())
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(queued, 1, "import.pdf job must be queued for mixed-channel photo");
    Ok(())
}

/// Isolated red-proof test for `flags ? 'shc'` detection: a clinical-only `text/plain` document
/// with `flags.shc` set (and channel `upload`, not `shc`) that holds a current clinical record
/// must refuse to move.
#[tokio::test]
async fn a_text_plain_shc_with_flags_shc_and_clinical_record_refuses_to_move() -> R {
    let env = Env::new().await?;
    let mut c = env.db.pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (lucia, user) = (fam.profile("lucia"), fam.user("alex"));

    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (doc, _) = sensitive_upload(&mut tx, &env, &fam, "alex", "synthetic-alex-flags", &[]).await?;
    let current_conditions: i64 = sqlx::query_scalar(
        "select count(*) from condition f join src s on s.id = f.src_id \
         where s.document_id = $1 and f.status = 'current'",
    )
    .bind(doc)
    .fetch_one(&mut *tx)
    .await?;
    assert!(
        current_conditions > 0,
        "clinical-only flags.shc fixture must create a current Condition"
    );
    sqlx::query(
        "update document set mime = 'text/plain', \
         flags = flags || jsonb_build_object('shc', '[{\"jws\":\"synthetic\"}]'::jsonb) where id = $1",
    )
    .bind(doc)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let refused = ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &env.blobs, doc, lucia, user, None).await;
    tx.commit().await?;
    assert!(
        matches!(refused, Err(Error::Review(_))),
        "text/plain document with flags.shc and clinical record must refuse to move: {refused:?}"
    );
    Ok(())
}

/// Isolated red-proof test for `has_non_family_open`: an SHC (`application/smart-health-card`)
/// whose only content is an open non-family `fhir_unmapped` review item must refuse to move.
#[tokio::test]
async fn an_shc_with_only_an_open_non_family_review_item_refuses_to_move() -> R {
    let env = Env::new().await?;
    let mut c = env.db.pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (alex, lucia, user) = (fam.profile("alex"), fam.profile("lucia"), fam.user("alex"));

    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        b"shc:/synthetic-open-item-only",
        "card.smart-health-card",
        "application/smart-health-card",
    )
    .await?;
    review::create_item(
        &mut tx,
        &review::ReviewItemIn {
            kind: "fhir_unmapped".into(),
            household_id: Some(fam.household_id),
            profile_id: Some(alex),
            payload: json!({"resource_type": "CarePlan"}),
            reasons: vec!["unmapped".into()],
            document_id: Some(doc),
            candidate_row_id: None,
            observation_id: None,
            ref_table: None,
            ref_id: None,
            row_conf: None,
            proposed_by_token: None,
            context_documents: None,
            context_src_ids: None,
        },
    )
    .await?;
    tx.commit().await?;

    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let refused = ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &env.blobs, doc, lucia, user, None).await;
    tx.commit().await?;
    assert!(
        matches!(refused, Err(Error::Review(_))),
        "SHC with only an open non-family review item must refuse to move: {refused:?}"
    );
    Ok(())
}

/// Round 9 item 1 (CR 4946143634): a mixed-channel photo (`upload` + `shc`) whose only open item
/// is `pending_document` (which `import.pdf` recreates on the destination) must still move and
/// queue `import.pdf`.
#[tokio::test]
async fn a_mixed_channel_photo_with_open_pending_document_moves_and_queues_import_pdf() -> R {
    let env = Env::new().await?;
    let mut c = env.db.pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (alex, lucia, user) = (fam.profile("alex"), fam.profile("lucia"), fam.user("alex"));

    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        b"synthetic-mixed-photo-pending",
        "photo-pending.png",
        "image/png",
    )
    .await?;
    sqlx::query(
        "update document set flags = flags || jsonb_build_object('shc', '[{\"jws\":\"synthetic\"}]'::jsonb) where id = $1",
    )
    .bind(doc)
    .execute(&mut *tx)
    .await?;
    sqlx::query("insert into document_source (document_id, channel) values ($1, 'shc')")
        .bind(doc)
        .execute(&mut *tx)
        .await?;
    review::create_item(
        &mut tx,
        &review::ReviewItemIn {
            kind: "pending_document".into(),
            household_id: Some(fam.household_id),
            profile_id: Some(alex),
            payload: json!({"why": "image", "pages": [1]}),
            reasons: vec!["ocr_off".into()],
            document_id: Some(doc),
            candidate_row_id: None,
            observation_id: None,
            ref_table: None,
            ref_id: None,
            row_conf: None,
            proposed_by_token: None,
            context_documents: None,
            context_src_ids: None,
        },
    )
    .await?;
    tx.commit().await?;

    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let job = ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &env.blobs, doc, lucia, user, None).await?;
    tx.commit().await?;
    assert!(
        job.is_some(),
        "mixed-channel photo with open pending_document must move and queue import.pdf"
    );
    let queued: i64 =
        sqlx::query_scalar("select count(*) from job where kind = 'import.pdf' and payload->>'document_id' = $1")
            .bind(doc.to_string())
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(
        queued, 1,
        "import.pdf job must be queued after moving mixed-channel photo"
    );
    Ok(())
}

/// Round 9 item 2 (CR 4946143623): moving a retracted SHC that previously published a shared
/// relative must skip family rerouting, keep the card retracted, and open no family placement.
#[tokio::test]
async fn moving_a_retracted_shc_keeps_it_retracted_without_reopening_placement() -> R {
    let env = Env::new().await?;
    let mut c = env.db.pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (lucia, user) = (fam.profile("lucia"), fam.user("alex"));

    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let (doc, summary) = upload(
        &mut tx,
        &env,
        &fam,
        "alex",
        Some("synthetic-alex-retract-shc"),
        &[TOMAS],
    )
    .await?;
    assert_eq!((summary.accepted, summary.queued), (1, 0), "{summary:?}");
    sqlx::query(
        "update document set mime = 'application/smart-health-card', \
         flags = flags || jsonb_build_object('shc', '[{\"jws\":\"synthetic\"}]'::jsonb) where id = $1",
    )
    .bind(doc)
    .execute(&mut *tx)
    .await?;
    sqlx::query("update document_source set channel = 'shc' where document_id = $1")
        .bind(doc)
        .execute(&mut *tx)
        .await?;
    retract_document_facts_as_system(&mut tx, doc, "synthetic retraction").await?;
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(doc)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    let moved = ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &env.blobs, doc, lucia, user, None).await?;
    tx.commit().await?;
    assert_eq!(moved, None, "retracted SHC move must not queue import.pdf");

    let (status, profile_id): (String, Option<Uuid>) =
        sqlx::query_as("select status, profile_id from document where id = $1")
            .bind(doc)
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(status, "retracted", "moved retracted SHC must remain retracted");
    assert_eq!(profile_id, Some(lucia), "moved retracted SHC must update profile_id");

    let open_placements: i64 = sqlx::query_scalar(
        "select count(*) from family_document_placement where document_id = $1 and closed_in is null",
    )
    .bind(doc)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(
        open_placements, 0,
        "moving a retracted SHC must not reopen a family placement"
    );
    Ok(())
}
