//! Measurement for a scratch branch only: the rule before and after, per document.
mod lane_i;
use lane_i::{R, app};
use std::time::Instant;

#[tokio::test]
async fn speed614() -> R {
    let a = app().await?;
    let mut c = a.conn().await?;
    let carmen = a.family.profile("carmen");
    let o = lane_i::obs(carmen, "97", serde_json::json!({}));
    let src = ownhealth_core::provenance::SrcRef::New(lane_i::manual_src());
    let seed = ownhealth_core::observations::commit_observation(
        &mut c,
        &o,
        &src,
        ownhealth_core::observations::CommitOptions::new("person"),
    )
    .await?
    .id;
    let columns = async |c: &mut sqlx::PgConnection, table: &str| -> anyhow::Result<String> {
        Ok(sqlx::query_scalar(
            "select string_agg(quote_ident(column_name), ', ') from information_schema.columns \
             where table_schema = 'public' and table_name = $1 and is_generated = 'NEVER'",
        )
        .bind(table)
        .fetch_one(c)
        .await?)
    };
    sqlx::query("set session_replication_role = replica")
        .execute(&mut *c)
        .await?;
    let first = lane_i::lab_document(&mut c, &a, "carmen").await?.0;
    let d = columns(&mut c, "document").await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "insert into document ({d}) select {d} from (select (jsonb_populate_record(null::document, to_jsonb(t) || \
         jsonb_build_object('id', gen_random_uuid(), 'blob_sha256', '\\x' || encode(sha256(n::text::bytea), 'hex')))).* \
         from document t, generate_series(1, 299) n where t.id = $1) x"
    ))).bind(first).execute(&mut *c).await?;
    let ob = columns(&mut c, "observation").await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "insert into observation ({ob}) select {ob} from (select (jsonb_populate_record(null::observation, to_jsonb(t) || \
         jsonb_build_object('id', gen_random_uuid(), 'document_id', d.id))).* \
         from observation t, document d, generate_series(1, 20) n where t.id = $1 and d.profile_id = $2) x"
    ))).bind(seed).bind(carmen).execute(&mut *c).await?;
    // every file is linked to 20 results of other files, and one file to 3000
    let s = columns(&mut c, "src").await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "insert into src ({s}) select {s} from (select (jsonb_populate_record(null::src, to_jsonb(t) || \
         jsonb_build_object('id', 'src_speed_' || replace(d.id::text, '-', ''), 'document_id', d.id))).* \
         from src t join observation o on o.src_id = t.id and o.id = $1, document d where d.profile_id = $2) x"
    )))
    .bind(seed)
    .bind(carmen)
    .execute(&mut *c)
    .await?;
    sqlx::query(
        "insert into observation_link (observation_id, src_id, document_id) \
         select o.id, 'src_speed_' || replace(d.id::text, '-', ''), d.id from \
         (select id, row_number() over (order by id) n from document where profile_id = $1) d \
         join (select id, row_number() over (order by id) n from observation where profile_id = $1) o \
         on (o.n % 300) + 1 = d.n or (d.n = 1 and o.n <= 3000) on conflict do nothing",
    )
    .bind(carmen)
    .execute(&mut *c)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../../migrations/1801_document_sensitive_pregnancy.sql"
    ))
    .execute(&mut *c)
    .await?;
    sqlx::query("alter function oh_document_is_sensitive(uuid) rename to rule_before")
        .execute(&mut *c)
        .await?;
    sqlx::raw_sql(include_str!(
        "../../../../migrations/1910_document_sensitive_linked.sql"
    ))
    .execute(&mut *c)
    .await?;
    sqlx::query("analyze").execute(&mut *c).await?;
    let sizes: (i64, i64, i64) = sqlx::query_as(
        "select (select count(*) from document), (select count(*) from observation), (select count(*) from observation_link)",
    ).fetch_one(&mut *c).await?;
    println!("SPEED sizes documents, results, links: {sizes:?}");
    for round in 0..3 {
        for rule in ["rule_before", "oh_document_is_sensitive"] {
            let t = Instant::now();
            let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "select count(*) from document where not {rule}(id)"
            )))
            .fetch_one(&mut *c)
            .await?;
            println!("SPEED round {round} {rule}: {n} open in {:?}", t.elapsed());
        }
    }
    for clause in [
        "select 1 from observation_link l join observation o on o.id = l.observation_id where l.document_id = $1 and cardinality(o.sensitivity) > 0",
        "select 1 from src s join observation_link l on l.src_id = s.id join observation o on o.id = l.observation_id where s.document_id = $1 and cardinality(o.sensitivity) > 0",
    ] {
        let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("explain (analyze, buffers) {clause}")))
            .bind(first)
            .fetch_all(&mut *c)
            .await?;
        println!("SPEED plan\n{}", plan.join("\n"));
    }
    Ok(())
}
