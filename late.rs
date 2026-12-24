/// Scratch: a finding whose variant the older app did not know at its last comparison. No calls file, the switch is on.
#[tokio::test]
async fn late_finding() -> R {
    for (what, then, now) in [
        ("P/LP before and now", PLP, PLP),
        ("P/LP before, now not", PLP, VUS),
        ("P/LP only now", VUS, PLP),
        ("never P/LP", VUS, VUS),
    ] {
        for late in [true, false] {
            let f = Fx::new().await?;
            let row = |class| [(1, MTHFR, 900_030, class, "MTHFR"), ONE[1]];
            {
                let mut c = f.e.conn().await?;
                f.e.seed(&mut c, "alex", &synthetic::alex_facts(), &[]).await?;
            }
            let mut c = f.e.conn().await?;
            let kept: Vec<(uuid::Uuid, Value)> =
                sqlx::query_as("select id, fact from genome_finding where gene = 'MTHFR'")
                    .fetch_all(&mut *c)
                    .await?;
            assert!(!kept.is_empty());
            if late {
                sqlx::raw_sql(
                    "begin; set local session_replication_role = replica; \
                     update genome_finding set fact = jsonb_set(fact, '{variants}', '[]') where gene = 'MTHFR'; commit",
                )
                .execute(&mut *c)
                .await?;
            }
            let path = f.e.dir.path().join("used.vcf");
            std::fs::write(&path, text(5, &row(then)))?;
            clinvar::diff_release(&f.e.db.pool, &f.e.blobs, &path).await?;
            let stored: i64 = sqlx::query_scalar("select count(*) from clinvar_carried where variation_id = 900030")
                .fetch_one(&mut *c)
                .await?;
            assert_eq!(stored, i64::from(!late), "{what}: the rows of the older app");
            make_older(&f.e, false).await?;
            sqlx::query("set session_replication_role = replica")
                .execute(&mut *c)
                .await?;
            for (id, fact) in &kept {
                sqlx::query("update genome_finding set fact = $2 where id = $1")
                    .bind(id)
                    .bind(fact)
                    .execute(&mut *c)
                    .await?;
            }
            sqlx::query("set session_replication_role = origin")
                .execute(&mut *c)
                .await?;
            drop(c);
            let before = f.state().await?;
            f.publish(5, &row(then))?;
            f.newest(12, &row(now))?;
            let id = f.source(json!({})).await?.id;
            f.poll(id).await?;
            f.newest(19, &row(now))?;
            f.poll(id).await?;
            let told: Vec<(String, String, bool, Option<bool>, String)> = sqlx::query_as(
                "select e.release_to, e.kind, e.alerted, r.minor, concat_ws(' ', e.fact_id, e.release_from, e.old ->> 'class', e.new ->> 'class', d.status) \
                 from genome_event e join genome_dataset d on d.id = e.dataset_id left join genome_event_reader r on r.event_id = e.id \
                 where e.variation_id = 900030 order by 1, 2, 4",
            )
            .fetch_all(&f.e.db.pool)
            .await?;
            for minor in [false, true] {
                let read: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "select e.release_to, e.kind from genome_event e where e.variation_id = 900030 and not {} \
                     and not ({minor} and (e.sensitive or e.adult_onset or e.carrier)) order by 1, 2",
                    clinvar::other_reader_sql("e", minor)
                )))
                .fetch_all(&f.e.db.pool)
                .await?;
                println!("LATE {what} | joined later {late} | minor {minor} reads {read:?}");
                let once: std::collections::HashSet<_> = read.iter().collect();
                assert_eq!(
                    once.len(),
                    read.len(),
                    "{what}, joined later {late}, minor {minor}: told twice"
                );
            }
            let alerts: Vec<(String,)> = sqlx::query_as(
                "select payload ->> 'release_to' from review_item where kind = 'genome_reinterpretation' \
                 and ref_id in (select id from genome_event where variation_id = 900030) order by 1",
            )
            .fetch_all(&f.e.db.pool)
            .await?;
            println!("LATE {what} | joined later {late} | alerts on file {alerts:?}");
            let after = f.state().await?;
            println!(
                "LATE {what} | joined later {late} | {} {:?} | lines before {} | {told:?}",
                after.0, after.1, before.2
            );
        }
    }
    Ok(())
}
