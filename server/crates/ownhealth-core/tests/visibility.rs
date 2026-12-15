//! `visibility::Audience::document_sql` decides exactly what `Audience::sees` decides for a document,
//! on real document rows: every type (and none), a CGM flag and the sensitive-document rule.

mod common;

use common::*;
use ownhealth_core::access::scope_set;
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::documents::{NewDocument, create_document, document_is_sensitive};
use ownhealth_core::testing::TestDb;
use ownhealth_core::visibility::{Audience, Fact};
use serde_json::json;

#[tokio::test]
async fn document_sql_and_rust_decide_the_same() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let fam = family(&mut c).await?;
    let mut docs = Vec::new();
    for (i, doc_type) in [
        Some("lab_report"),
        Some("discharge"),
        Some("other"),
        Some("genomics"),
        Some("wearables"),
        Some("prescription"),
        None,
    ]
    .into_iter()
    .enumerate()
    {
        for cgm in [false, true] {
            for sensitive in [false, true] {
                let bytes = format!("synthetic document {i} {cgm} {sensitive}");
                let sha = blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Reference, bytes.as_bytes())?;
                let d = create_document(
                    &mut c,
                    &NewDocument::upload(
                        fam.household_id,
                        Some(fam.profile("alex")),
                        &sha,
                        "application/pdf",
                        bytes.len() as i64,
                    ),
                )
                .await?;
                let mut flags = json!({});
                if cgm {
                    flags["cgm_csv"] = json!({"rows": 1});
                }
                if sensitive {
                    flags["sensitive"] = json!(true);
                }
                sqlx::query("update document set doc_type = $2, flags = $3 where id = $1")
                    .bind(d.id)
                    .bind(doc_type)
                    .bind(&flags)
                    .execute(&mut *c)
                    .await?;
                assert_eq!(document_is_sensitive(&mut c, d.id).await?, sensitive);
                docs.push((d.id, doc_type, cgm, sensitive));
            }
        }
    }
    for scopes in [
        vec!["read:summary"],
        vec!["read:records"],
        vec!["read:records", "read:sensitive"],
        vec!["read:labs"],
        vec!["read:wearables", "read:sensitive"],
        vec!["read:genome", "read:labs", "read:records"],
    ] {
        let r = Audience::of_scopes(&scope_set(scopes.iter().copied()));
        for (id, doc_type, cgm, sensitive) in &docs {
            let got: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "select {} from document d where d.id = $1",
                r.document_sql("d")
            )))
            .bind(id)
            .fetch_one(&mut *c)
            .await?;
            let want = r.sees(Fact::document(*doc_type, *cgm, *sensitive));
            assert_eq!(got, want, "{scopes:?} {doc_type:?} cgm={cgm} sensitive={sensitive}");
        }
    }
    Ok(())
}
