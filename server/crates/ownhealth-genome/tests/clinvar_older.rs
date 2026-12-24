//! The release that an older app compared last is read again (clinvar_older.rs, genomics.md 9). All data is synthetic.
mod common;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::NaiveDate;
use common::{Env, R, env};
use md5::{Digest, Md5};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::jobs::JobContext;
use ownhealth_core::sources::{self, NewSource, Source, SourcePatch};
use ownhealth_genome::clinvar_fetch::{self, POLL_SECONDS, Published, WAITS_ERROR, poll_from};
use ownhealth_genome::synthetic::{self, VcfRow, write_vcf};
use ownhealth_genome::{clinvar, clinvar_older};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MTHFR: i64 = 11_796_321;
const LCT: i64 = 135_851_076;
const TPMT: i64 = 18_130_687;
const CFTR: i64 = 117_559_593;
const PLP: &str = "Pathogenic";
const VUS: &str = "Uncertain_significance";

/// (chrom, pos, record, class, gene), always G>A
type Row = (u8, i64, i64, &'static str, &'static str);
const ONE: [Row; 2] = [(1, MTHFR, 900_030, VUS, "MTHFR"), (2, LCT, 900_020, VUS, "LCT")];

fn day(d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 10, d).unwrap_or_default()
}

fn text(date: u32, rows: &[Row]) -> String {
    let mut out = format!(
        "##fileformat=VCFv4.1\n##fileDate=202610{date:02}\n##reference=GRCh38\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n"
    );
    for (chrom, pos, vid, class, gene) in rows {
        out.push_str(&format!(
            "{chrom}\t{pos}\t{vid}\tG\tA\t.\t.\tCLNREVSTAT=criteria_provided,_single_submitter;CLNSIG={class};GENEINFO={gene}:1\n"
        ));
    }
    out
}

fn gz(text: &str) -> anyhow::Result<Vec<u8>> {
    use std::io::Write;
    let mut w = noodles::bgzf::io::Writer::new(Vec::new());
    w.write_all(text.as_bytes())?;
    Ok(w.finish()?)
}

fn sum(data: &[u8], name: &str) -> String {
    format!("{}  /inside/product/{name}\n", hex::encode(Md5::digest(data)))
}

#[test]
fn only_the_whole_published_file_of_the_day_is_taken() -> R {
    let dir = tempfile::tempdir()?;
    let name = "clinvar_20261005.vcf.gz";
    let path = dir.path().join(name);
    let good = gz(&text(5, &ONE))?;
    let try_it = |data: &[u8], published: &str| -> anyhow::Result<bool> {
        std::fs::write(&path, data)?;
        Ok(clinvar_older::check(&path, day(5), published).is_ok())
    };
    assert!(try_it(&good, &sum(&good, name))?, "the published file");
    assert!(try_it(
        &good,
        &sum(&good, name)
            .to_uppercase()
            .replace("/INSIDE/PRODUCT/CLINVAR_20261005.VCF.GZ", name)
    )?);
    let mut changed = good.clone();
    let at = changed.len() / 2;
    changed[at] ^= 1;
    assert!(!try_it(&changed, &sum(&good, name))?, "a changed byte");
    let other_rows = gz(&text(5, &UP))?;
    assert!(!try_it(&other_rows, &sum(&good, name))?, "a wrong checksum");
    let other_day = gz(&text(12, &ONE))?;
    assert!(!try_it(&other_day, &sum(&other_day, name))?, "another day inside");
    let cut = &good[..good.len() - 40];
    assert!(!try_it(cut, &sum(&good, name))?, "a cut file");
    assert!(
        !try_it(cut, &sum(cut, name))?,
        "a cut file that agrees with its checksum"
    );
    for published in [
        "",
        "<!DOCTYPE html> <html>",
        &sum(&good, "clinvar_20261012.vcf.gz"),
        &sum(&good, name)[..32],
    ] {
        assert!(!try_it(&good, published)?, "{published:?}");
    }
    let old_build = gz(&text(5, &ONE).replace("GRCh38", "GRCh37"))?;
    assert!(!try_it(&old_build, &sum(&old_build, name))?, "another build");
    Ok(())
}

type Files = Arc<Mutex<HashMap<String, Vec<u8>>>>;
type Asked = Arc<Mutex<Vec<String>>>;

/// A server that serves `files` by name, answers 404 for others, and keeps each request as it came.
async fn serve() -> anyhow::Result<(String, Files, Asked)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let at = format!("http://{}/weekly/clinvar.vcf.gz", listener.local_addr()?);
    let (files, asked): (Files, Asked) = Default::default();
    let (f, a) = (files.clone(), asked.clone());
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            let name = request
                .split(' ')
                .nth(1)
                .and_then(|p| p.rsplit('/').next())
                .unwrap_or_default()
                .to_string();
            let body = f.lock().ok().and_then(|f| f.get(&name).cloned());
            if let Ok(mut a) = a.lock() {
                a.push(request);
            }
            let status = if body.is_some() { "200 OK" } else { "404 Not Found" };
            let body = body.unwrap_or_default();
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(head.as_bytes()).await;
            let _ = s.write_all(&body).await;
        }
    });
    Ok((at, files, asked))
}

fn put(files: &Files, name: &str, data: Vec<u8>) {
    if let Ok(mut f) = files.lock() {
        f.insert(name.into(), data);
    }
}

fn names(asked: &Asked) -> Vec<String> {
    let mut a = asked.lock().map(|mut a| std::mem::take(&mut *a)).unwrap_or_default();
    a.iter_mut()
        .for_each(|r| *r = r.split(' ').nth(1).unwrap_or_default().replace("/weekly/", ""));
    a
}

/// Alex, with or without a calls file, last compared by an older app with a release of these rows.
async fn older_app(e: &Env, calls: bool, used: &[Row], places: bool) -> R {
    let mut c = e.conn().await?;
    let mut files = Vec::new();
    if calls {
        let rows = [("chr1", MTHFR), ("chr2", LCT)].map(|(chrom, pos)| VcfRow::new(chrom, pos, "G", "A", "0/1"));
        files.push(("calls_vcf".to_string(), write_vcf("AR-01.vcf.gz", &rows, "AR-01")?));
    }
    let (facts, attached) = synthetic::with_files(&synthetic::alex_facts(), &e.blobs, BlobOwner::Reference, &files)?;
    e.seed(&mut c, "alex", &facts, &attached).await?;
    let path = e.dir.path().join("used.vcf");
    std::fs::write(&path, text(5, used))?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &path).await?;
    make_older(e, places).await
}

async fn make_older(e: &Env, places: bool) -> R {
    let mut c = e.conn().await?;
    sqlx::raw_sql(
        "delete from clinvar_finding_state; delete from clinvar_finding_baseline; delete from genome_event_reader",
    )
    .execute(&mut *c)
    .await?;
    if !places {
        sqlx::raw_sql("update clinvar_carried set chrom = null, pos = null, ref_allele = null, alt_allele = null")
            .execute(&mut *c)
            .await?;
    }
    Ok(())
}

struct Fx {
    e: Env,
    ctx: JobContext,
    at: Published,
    files: Files,
    asked: Asked,
}

impl Fx {
    async fn new() -> anyhow::Result<Fx> {
        ownhealth_core::sources::register();
        ownhealth_genome::register();
        let e = env().await?;
        let ctx = JobContext::new(
            e.db.pool.clone(),
            Arc::new(e.db.settings(e.dir.path())?),
            e.blobs.clone(),
        );
        let (url, files, asked) = serve().await?;
        let at = Published {
            url,
            allow_private: true,
        };
        Ok(Fx {
            e,
            ctx,
            at,
            files,
            asked,
        })
    }

    fn newest(&self, d: u32, rows: &[Row]) -> R {
        put(&self.files, "clinvar.vcf.gz", gz(&text(d, rows))?);
        Ok(())
    }

    fn publish(&self, d: u32, rows: &[Row]) -> anyhow::Result<Vec<u8>> {
        let (name, data) = (clinvar_older::file_name(day(d)), gz(&text(d, rows))?);
        put(&self.files, &format!("{name}.md5"), sum(&data, &name).into_bytes());
        put(&self.files, &name, data.clone());
        Ok(data)
    }

    async fn source(&self, config: Value) -> anyhow::Result<Source> {
        let mut c = self.e.conn().await?;
        let id = sources::create_source(
            &mut c,
            &NewSource {
                config,
                poll_seconds: Some(POLL_SECONDS),
                ..NewSource::new(self.e.fam.household_id, "clinvar", "ClinVar")
            },
        )
        .await?;
        let on = SourcePatch {
            enabled: Some(true),
            ..SourcePatch::default()
        };
        Ok(sources::update_source(&mut c, id, &on).await?)
    }

    /// One run as the poll job records it.
    async fn poll(&self, id: uuid::Uuid) -> anyhow::Result<Source> {
        let mut c = self.e.conn().await?;
        let gone = || anyhow::anyhow!("the source is gone");
        let s = sources::get_source(&mut c, id).await?.ok_or_else(gone)?;
        let run = sources::begin_run(&mut c, id, "poll", None).await?;
        let out = poll_from(self.ctx.clone(), s, &self.at)
            .await
            .map_err(|e| anyhow::anyhow!(e.text()))?;
        sources::finish_run(&mut c, run, Ok(&out)).await?;
        sources::get_source(&mut c, id).await?.ok_or_else(gone)
    }

    /// (state, last compared release, changes, alerts, rows of the last release)
    async fn state(&self) -> anyhow::Result<(String, Option<NaiveDate>, i64, i64, i64)> {
        Ok(sqlx::query_as(
            "select d.clinvar_state, d.clinvar_compared, (select count(*) from genome_event), \
             (select count(*) from review_item where kind = 'genome_reinterpretation'), \
             (select count(*) from clinvar_carried) from genome_dataset d",
        )
        .fetch_one(&self.e.db.pool)
        .await?)
    }

    async fn queued(&self) -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar("select count(*) from job where state = 'queued'")
            .fetch_one(&self.e.db.pool)
            .await?)
    }
}

const UP: [Row; 2] = [(1, MTHFR, 900_030, PLP, "MTHFR"), (2, LCT, 900_020, VUS, "LCT")];

/// Until the older release is there, the dataset keeps its history, its alerts and its last release. The run is an
/// error, so it is tried again after one hour, then two, and no pass of the scheduler queues it in between. Then each
/// change is told once, also when releases went by.
#[tokio::test]
async fn a_dataset_waits_for_the_older_release_and_then_catches_up_once() -> R {
    let f = Fx::new().await?;
    older_app(&f.e, true, &ONE, true).await?;
    f.newest(12, &UP)?;
    let s = f.source(json!({})).await?;
    let before = f.state().await?;
    for (n, bad) in ["nothing", "no checksum", "another file"].iter().enumerate() {
        match n {
            1 => put(&f.files, "clinvar_20261005.vcf.gz", gz(&text(5, &ONE))?),
            2 => put(
                &f.files,
                "clinvar_20261005.vcf.gz.md5",
                sum(b"x", "clinvar_20261005.vcf.gz").into_bytes(),
            ),
            _ => {}
        }
        let s = f.poll(s.id).await?;
        let now = f.state().await?;
        assert_eq!(now.0, "awaiting_comparison", "{bad}");
        assert_eq!(
            (now.1, now.2, now.3, now.4),
            (before.1, before.2, before.3, before.4),
            "{bad}"
        );
        assert_eq!(s.consecutive_failures, i32::try_from(n + 1)?, "{bad}");
        assert_eq!(s.last_error.as_deref(), Some(WAITS_ERROR), "{bad}");
        for _ in 0..3 {
            clinvar_fetch::add_default_sources(f.ctx.clone()).await?;
        }
        assert_eq!(
            f.queued().await?,
            0,
            "{bad}: a pass of the scheduler queued the source again"
        );
        let mut c = f.e.conn().await?;
        let hours = 1 << n;
        for (ago, due) in [(hours * 60 - 5, 0), (hours * 60 + 5, 1)] {
            sqlx::query("update source set last_run_at = now() - make_interval(mins => $1)")
                .bind(ago)
                .execute(&mut *c)
                .await?;
            assert_eq!(
                sources::schedule_due(&mut c).await?.len(),
                due,
                "{bad}: after {ago} minutes"
            );
        }
        sqlx::query("delete from job").execute(&mut *c).await?;
    }
    f.publish(5, &ONE)?;
    f.newest(26, &UP)?;
    names(&f.asked);
    let s = f.poll(s.id).await?;
    assert_eq!((s.consecutive_failures, s.last_error_at.is_some()), (0, true));
    assert_eq!(
        names(&f.asked),
        [
            "clinvar_20261005.vcf.gz",
            "clinvar_20261005.vcf.gz.md5",
            "clinvar.vcf.gz"
        ]
    );
    let now = f.state().await?;
    assert_eq!((now.0.as_str(), now.1), ("compared", Some(day(26))));
    assert_eq!((now.2 - before.2, now.3 - before.3), (1, 1), "one change, told once");
    f.newest(28, &UP)?;
    f.poll(s.id).await?;
    let last = f.state().await?;
    assert_eq!((last.1, last.2, last.3), (Some(day(28)), now.2, now.3));
    assert_eq!(
        names(&f.asked),
        ["clinvar.vcf.gz"],
        "the older release is not asked for again"
    );
    let mut kept: Vec<(NaiveDate, String)> =
        sqlx::query_as("select release_date, release_sha256 from clinvar_finding_state order by 1")
            .fetch_all(&f.e.db.pool)
            .await?;
    kept.retain(|(date, _)| *date > day(5));
    let digest = |d: u32| -> anyhow::Result<_> { Ok((day(d), hex::encode(sha2::Sha256::digest(gz(&text(d, &UP))?)))) };
    assert_eq!(
        kept,
        [digest(26)?, digest(28)?],
        "the digest of each file that was read"
    );
    let left = std::fs::read_dir(f.e.dir.path().join("blobs/tmp"))?.count();
    assert_eq!(left, 0, "downloaded files are deleted");
    Ok(())
}

/// The rows that an older app kept must be the ones of the file, both ways. A place counts if there is one: the last
/// release kept none, so a record that stood at another variant is not seen there (a known limit).
#[tokio::test]
async fn a_dataset_with_calls_goes_on_only_if_its_rows_are_the_ones_of_the_file() -> R {
    let class = [(1, MTHFR, 900_030, PLP, "MTHFR"), ONE[1]];
    let gene = [(1, MTHFR, 900_030, VUS, "OTHER"), ONE[1]];
    let extra = [ONE[0], (1, MTHFR, 900_099, VUS, "MTHFR"), ONE[1]];
    let moved = [(1, MTHFR, 900_020, VUS, "LCT"), (2, LCT, 900_030, VUS, "MTHFR")];
    for places in [true, false] {
        for (what, published, used, goes_on) in [
            ("the published rows", &ONE[..], &ONE[..], true),
            ("another class", &ONE[..], &class, false),
            ("another gene", &ONE[..], &gene, false),
            ("a record more", &ONE[..], &extra, false),
            ("a record less", &ONE[..], &ONE[..1], false),
            ("no rows", &ONE[..], &[], false),
            ("places changed", &ONE[..], &moved, !places),
            ("no rows, and none in the file", &[], &[], true),
        ] {
            let f = Fx::new().await?;
            older_app(&f.e, true, used, places).await?;
            f.publish(5, published)?;
            f.newest(12, &UP)?;
            let s = f.source(json!({})).await?;
            f.poll(s.id).await?;
            let now = f.state().await?.0;
            let want = if goes_on { "compared" } else { "awaiting_comparison" };
            assert_eq!(now, want, "{what}, places on file: {places}");
        }
    }
    Ok(())
}

/// One record has two rows in a file, at two variants of the person. An older app kept the first of them, so that one
/// passes and the other does not.
#[tokio::test]
async fn a_record_with_two_rows_in_the_file_counts_with_its_first() -> R {
    let twice = [(1, MTHFR, 900_030, VUS, "MTHFR"), (2, LCT, 900_030, PLP, "LCT"), ONE[1]];
    for places in [true, false] {
        for (what, kept, goes_on) in [
            ("the first row", [twice[0], ONE[1]], true),
            ("the second row", [twice[1], ONE[1]], false),
        ] {
            let f = Fx::new().await?;
            older_app(&f.e, true, &kept, places).await?;
            f.publish(5, &twice)?;
            f.newest(12, &UP)?;
            let s = f.source(json!({})).await?;
            f.poll(s.id).await?;
            let want = if goes_on { "compared" } else { "awaiting_comparison" };
            assert_eq!(f.state().await?.0, want, "{what}, places on file: {places}");
        }
    }
    Ok(())
}

/// A dataset that no file helps is no failed run: its rows do not fit, there are none, or it has no calls file. The record
/// of the run is the same for each cause with a calls file. No pass of the scheduler queues the source for it, and no
/// file is asked for again while nothing else is to be compared. Another genome is compared as before.
#[tokio::test]
async fn a_wait_that_no_file_ends_is_no_failed_run() -> R {
    let class = [(1, MTHFR, 900_030, PLP, "MTHFR"), ONE[1]];
    let mut first: Option<Value> = None;
    for (what, calls, used) in [
        ("no rows", true, &[][..]),
        ("another class", true, &class),
        ("a record less", true, &ONE[..1]),
        ("no calls file", false, &ONE),
    ] {
        let f = Fx::new().await?;
        older_app(&f.e, calls, used, true).await?;
        f.publish(5, &ONE)?;
        f.newest(12, &UP)?;
        let s = f.source(json!({})).await?;
        let s = f.poll(s.id).await?;
        let run: Value = sqlx::query_scalar(
            "select to_jsonb(r) - 'id' - 'source_id' - 'started_at' - 'finished_at' from source_run r",
        )
        .fetch_one(&f.e.db.pool)
        .await?;
        assert_eq!(
            (&run["status"], &run["error"]),
            (&json!("ok"), &Value::Null),
            "{what}: {run}"
        );
        assert_eq!(run["skipped"], json!({"waiting_for_older_release": 1}), "{what}: {run}");
        assert_eq!((s.consecutive_failures, s.last_error), (0, None), "{what}");
        let mut seen = json!([run, names(&f.asked), f.state().await?.0]);
        if calls {
            assert_eq!(
                first.get_or_insert_with(|| seen.clone()),
                &mut seen,
                "{what}: the cause"
            );
        }
        let before = f.state().await?;
        f.newest(19, &UP)?;
        for n in 0..3 {
            clinvar_fetch::add_default_sources(f.ctx.clone()).await?;
            assert_eq!(
                f.queued().await?,
                0,
                "{what}: a pass of the scheduler queued the source"
            );
            let s = f.poll(s.id).await?;
            assert_eq!(s.consecutive_failures, 0, "{what}, run {n}");
            assert_eq!(
                names(&f.asked),
                Vec::<String>::new(),
                "{what}, run {n}: a file for nothing"
            );
            assert_eq!(f.state().await?, before, "{what}, run {n}");
        }
        {
            let mut c = f.e.conn().await?;
            f.e.seed(&mut c, "lucia", &synthetic::lucia_facts(), &[]).await?;
        }
        f.poll(s.id).await?;
        assert_eq!(names(&f.asked), ["clinvar.vcf.gz"], "{what}: another genome");
        let states: Vec<(String, String, Option<NaiveDate>)> = sqlx::query_as(
            "select p.slug, d.clinvar_state, d.clinvar_compared from genome_dataset d join profile p on p.id = d.profile_id order by 1",
        )
        .fetch_all(&f.e.db.pool)
        .await?;
        let want = [
            ("alex".to_string(), "awaiting_comparison".to_string(), Some(day(5))),
            ("lucia".to_string(), "compared".to_string(), Some(day(19))),
        ];
        assert_eq!(states, want, "{what}");
        clinvar_fetch::add_default_sources(f.ctx.clone()).await?;
        assert_eq!(f.queued().await?, 0, "{what}: queued again after the other genome");
    }
    Ok(())
}

/// Two children have the same calls, and one has a hidden finding. For each cause the row of the source, the record of the
/// run, the files that are asked for, the state and the time of the next run are the same.
#[tokio::test]
async fn what_a_wait_shows_on_the_source_does_not_depend_on_a_hidden_finding() -> R {
    let first = [(6, TPMT, 900_050, VUS, "TPMT"), (7, CFTR, 900_060, VUS, "CFTR")];
    let class = [first[0], (7, CFTR, 900_060, PLP, "CFTR")];
    let hidden_class = [(6, TPMT, 900_050, PLP, "TPMT"), first[1]];
    for calls in [true, false] {
        for (what, used, there) in [
            ("not at hand", &first[..], false),
            ("no rows", &[], true),
            ("another class at one variant", &class, true),
            ("another class at the other variant", &hidden_class, true),
            ("the published rows", &first, true),
        ] {
            let mut seen = Vec::new();
            for hidden in [true, false] {
                let f = Fx::new().await?;
                child(&f.e, calls, used, hidden).await?;
                if there {
                    f.publish(5, &first)?;
                }
                f.newest(12, &class)?;
                let id = f.source(json!({})).await?.id;
                let mut one = Vec::new();
                for _ in 0..3 {
                    f.poll(id).await?;
                    clinvar_fetch::add_default_sources(f.ctx.clone()).await?;
                    let shown: Value = sqlx::query_scalar(
                        "select jsonb_build_object('run', to_jsonb(r) - 'id' - 'source_id' - 'started_at' - 'finished_at', \
                         'source', to_jsonb(s) - array['id', 'household_id', 'created_at', 'last_run_at', 'last_success_at', \
                         'last_error_at'], 'failed', s.last_error_at is not null, 'worked', s.last_success_at is not null, \
                         'queued', (select count(*) from job), 'state', (select jsonb_agg(jsonb_build_array(d.clinvar_state, \
                         d.clinvar_compared, d.clinvar_checked_release, d.clinvar_basis, d.clinvar_error)) from genome_dataset d)) \
                         from source s join source_run r on r.source_id = s.id order by r.id desc limit 1",
                    )
                    .fetch_one(&f.e.db.pool)
                    .await?;
                    one.push((names(&f.asked), shown));
                }
                seen.push(one);
            }
            assert_eq!(seen[0], seen[1], "{what}, calls {calls}");
            if !calls {
                assert_eq!(
                    seen[0][0].1["run"]["status"], "ok",
                    "{what}: without a calls file the rows decide nothing"
                );
                assert_eq!(
                    seen[0][0].0,
                    ["clinvar.vcf.gz"],
                    "{what}: without a calls file no older file is read"
                );
                assert_eq!(seen[0][0].1["state"][0][0], "awaiting_comparison", "{what}");
            }
        }
    }
    Ok(())
}

/// Lucia, with one finding that shows and perhaps one that the minor rule keeps back, as the last release left her.
async fn child(e: &Env, calls: bool, used: &[Row], hidden: bool) -> R {
    let mut doc = synthetic::lucia_facts();
    let sample = doc["subject"]["sample_id"].as_str().unwrap_or_default().to_string();
    let mut facts: Vec<Value> = doc["facts"].as_array().into_iter().flatten().cloned().collect();
    facts.retain(|f| f["gene"] == "TPMT" || (hidden && f["gene"] == "CFTR"));
    for fact in &mut facts {
        let (chrom, pos) = if fact["gene"] == "TPMT" {
            ("chr6", TPMT)
        } else {
            ("chr7", CFTR)
        };
        let vrs = synthetic::vrs_id(chrom, pos, "G", "A");
        if fact["gene"] == "CFTR" {
            fact["id"] = json!(ownhealth_genome::fact_id("carrier", "CFTR", &vrs));
        }
        fact["variants"] = json!([{"chrom": chrom, "pos": pos, "ref": "G", "alt": "A", "vrs_id": vrs,
            "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}}]);
    }
    doc["facts"] = json!(facts);
    let mut files = Vec::new();
    if calls {
        let rows = [("chr6", TPMT), ("chr7", CFTR)].map(|(chrom, pos)| VcfRow::new(chrom, pos, "G", "A", "0/1"));
        files.push((
            "calls_vcf".to_string(),
            write_vcf(&format!("{sample}.vcf.gz"), &rows, &sample)?,
        ));
    }
    let (facts, attached) = synthetic::with_files(&doc, &e.blobs, BlobOwner::Reference, &files)?;
    let mut c = e.conn().await?;
    e.seed(&mut c, "lucia", &facts, &attached).await?;
    let kept: i64 = sqlx::query_scalar("select count(*) from genome_finding where carrier")
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(kept, i64::from(hidden), "the hidden finding");
    let path = e.dir.path().join("used.vcf");
    std::fs::write(&path, text(5, used))?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &path).await?;
    make_older(e, true).await
}

/// The last release named no finding in a line about a new record. The line gets the finding that shows at the first row
/// of the release that brought it, also when the next release has the record at another variant or no more. A line about
/// another variant gets none, wherever the next release has its record.
#[tokio::test]
async fn an_older_line_gets_its_finding_from_the_release_that_brought_it() -> R {
    const OTHER: Row = (8, 1_000, 900_099, VUS, "SYNTH1");
    let own: Row = (6, TPMT, 900_070, PLP, "TPMT");
    let moved: Row = (7, CFTR, 900_070, PLP, "TPMT");
    for hidden in [false, true] {
        for (what, used, next, shows) in [
            ("gone", vec![own], vec![OTHER], true),
            ("moved", vec![own], vec![moved, OTHER], true),
            ("moved to the finding", vec![moved], vec![own, OTHER], false),
            ("the first of two rows", vec![own, moved], vec![OTHER], true),
        ] {
            let what = format!("{what}, hidden finding {hidden}");
            let e = env().await?;
            child(&e, true, &used, hidden).await?;
            sqlx::raw_sql(
                "update genome_event set chrom = null, pos = null, ref_allele = null, alt_allele = null, fact_id = null, \
                 old = old - 'fact_id', sensitive = false, adult_onset = false, carrier = false; \
                 update clinvar_carried set chrom = null, pos = null, ref_allele = null, alt_allele = null",
            )
            .execute(&e.db.pool)
            .await?;
            let first = e.dir.path().join("first.vcf");
            std::fs::write(&first, text(5, &used))?;
            synthetic::publish(&first)?;
            let release = e.dir.path().join("next.vcf");
            std::fs::write(&release, text(12, &next))?;
            let report = clinvar::diff_release(&e.db.pool, &e.blobs, &release).await?;
            assert_eq!(report.datasets[0].skipped, None, "{what}");
            let sql = format!(
                "select e.fact_id is not null, {} from genome_event e where e.release_to = '2026-10-05' order by e.id limit 1",
                ownhealth_genome::withdrawal::supported_sql("e")
            );
            let lines: Vec<(bool, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(sql)).fetch_all(&e.db.pool).await?;
            assert_eq!(lines, [(shows, shows)], "the older line, {what}");
        }
    }
    Ok(())
}

/// Alex waits for the older file, and Carmen is compared every week. The new tries for Alex and the weekly run come close
/// together: Carmen gets every release once, no change is told twice, and Alex catches up once.
#[tokio::test]
async fn a_new_try_skips_no_weekly_release_and_tells_none_twice() -> R {
    let both = [UP[0], (2, LCT, 900_020, PLP, "LCT")];
    let f = Fx::new().await?;
    older_app(&f.e, true, &ONE, true).await?;
    let now: NaiveDate = sqlx::query_scalar("select current_date")
        .fetch_one(&f.e.db.pool)
        .await?;
    let ago = |days: u64| now.checked_sub_days(chrono::Days::new(days)).unwrap_or(now);
    let weekly = |days: u64, rows: &[Row]| -> R {
        let text = text(5, rows).replace("20261005", &ago(days).format("%Y%m%d").to_string());
        put(&f.files, "clinvar.vcf.gz", gz(&text)?);
        Ok(())
    };
    {
        let mut c = f.e.conn().await?;
        let mut doc = synthetic::alex_facts();
        doc["subject"]["sample_id"] = json!("CO-01");
        let rows = [("chr1", MTHFR), ("chr2", LCT)].map(|(chrom, pos)| VcfRow::new(chrom, pos, "G", "A", "0/1"));
        let files = [("calls_vcf".to_string(), write_vcf("CO-01.vcf.gz", &rows, "CO-01")?)];
        let (facts, attached) = synthetic::with_files(&doc, &f.e.blobs, BlobOwner::Reference, &files)?;
        f.e.seed(&mut c, "carmen", &facts, &attached).await?;
    }
    // (compared with, changes since the start) of a person
    let start: HashMap<String, i64> = HashMap::from([("alex".into(), told(&f, "alex").await?.1), ("carmen".into(), 0)]);
    let at = async |slug: &str| -> anyhow::Result<(Option<NaiveDate>, i64)> {
        let (date, n) = told(&f, slug).await?;
        Ok((date, n - start[slug]))
    };
    let id = f.source(json!({})).await?.id;
    let (small, all) = (
        vec!["clinvar_20261005.vcf.gz"],
        vec!["clinvar_20261005.vcf.gz", "clinvar.vcf.gz"],
    );
    weekly(14, &ONE)?;
    f.poll(id).await?;
    names(&f.asked);
    let first = at("carmen").await?;
    assert_eq!(first.0, Some(ago(14)));
    // the next weekly file is there: a new try takes it for Carmen, and the one after it finds nothing new
    weekly(7, &UP)?;
    f.poll(id).await?;
    assert_eq!(
        (names(&f.asked), at("carmen").await?),
        (all.iter().map(|s| s.to_string()).collect(), (Some(ago(7)), first.1 + 1))
    );
    f.poll(id).await?;
    assert_eq!(at("carmen").await?, (Some(ago(7)), first.1 + 1), "the same file again");
    names(&f.asked);
    weekly(0, &both)?;
    f.poll(id).await?;
    assert_eq!(
        (names(&f.asked), at("carmen").await?),
        (all.iter().map(|s| s.to_string()).collect(), (Some(ago(0)), first.1 + 2))
    );
    f.poll(id).await?;
    assert_eq!(
        (names(&f.asked), at("carmen").await?),
        (
            small.iter().map(|s| s.to_string()).collect(),
            (Some(ago(0)), first.1 + 2)
        )
    );
    assert_eq!(at("alex").await?, (Some(day(5)), 0), "Alex still waits");
    f.publish(5, &ONE)?;
    f.poll(id).await?;
    let last = (at("alex").await?, at("carmen").await?);
    assert_eq!(
        last,
        ((Some(ago(0)), 2), (Some(ago(0)), first.1 + 2)),
        "Alex catches up, Carmen has nothing new"
    );
    // the weekly run right after it
    f.poll(id).await?;
    assert_eq!(
        (at("alex").await?, at("carmen").await?),
        last,
        "the weekly run right after a new try"
    );
    Ok(())
}

async fn told(f: &Fx, slug: &str) -> anyhow::Result<(Option<NaiveDate>, i64)> {
    Ok(sqlx::query_as(
        "select d.clinvar_compared, (select count(*) from genome_event e where e.dataset_id = d.id) \
         from genome_dataset d where d.profile_id = $1",
    )
    .bind(f.e.profile(slug))
    .fetch_one(&f.e.db.pool)
    .await?)
}

/// A new try asks for the older file first. While it is not there, the newest release, a large file, is not fetched for
/// this dataset alone.
#[tokio::test]
async fn a_new_try_asks_for_the_older_file_first() -> R {
    let f = Fx::new().await?;
    older_app(&f.e, true, &ONE, true).await?;
    f.newest(12, &UP)?;
    let s = f.source(json!({})).await?;
    for n in 0..3 {
        let s = f.poll(s.id).await?;
        assert_eq!(
            (s.consecutive_failures, s.last_error.as_deref()),
            (n + 1, Some(WAITS_ERROR))
        );
        let asked = names(&f.asked);
        let want = if n == 0 {
            vec!["clinvar.vcf.gz", "clinvar_20261005.vcf.gz"]
        } else {
            vec!["clinvar_20261005.vcf.gz"]
        };
        assert_eq!(asked, want, "run {n}");
    }
    f.publish(5, &ONE)?;
    let s = f.poll(s.id).await?;
    assert_eq!((s.consecutive_failures, f.state().await?.0.as_str()), (0, "compared"));
    Ok(())
}

/// Without a calls file a dataset waits, whatever its rows are. Another dataset of the household is compared in the
/// same run.
#[tokio::test]
async fn a_dataset_without_calls_waits_and_holds_up_no_other() -> R {
    for used in [&ONE[..], &[]] {
        let f = Fx::new().await?;
        older_app(&f.e, false, used, true).await?;
        {
            let mut c = f.e.conn().await?;
            f.e.seed(&mut c, "lucia", &synthetic::lucia_facts(), &[]).await?;
        }
        f.publish(5, &ONE)?;
        f.newest(12, &UP)?;
        let s = f.source(json!({})).await?;
        f.poll(s.id).await?;
        let states: Vec<(String, String)> = sqlx::query_as(
            "select p.slug, d.clinvar_state from genome_dataset d join profile p on p.id = d.profile_id order by 1",
        )
        .fetch_all(&f.e.db.pool)
        .await?;
        let want =
            [("alex", "awaiting_comparison"), ("lucia", "compared")].map(|(a, b)| (a.to_string(), b.to_string()));
        assert_eq!(states, want);
        assert_eq!(
            names(&f.asked),
            ["clinvar.vcf.gz"],
            "a file that changes nothing is not fetched"
        );
    }
    Ok(())
}

/// A dataset that an older app compared, without a calls file, stays at that release for good: a person of age is told of
/// no later change either. The same genome file again, now with its calls file, is a duplicate and changes nothing. Only
/// another genome file of the sample is compared, and it tells the class that ClinVar has then. The first dataset still
/// waits.
#[tokio::test]
async fn only_another_genome_file_ends_a_wait_without_a_calls_file() -> R {
    let f = Fx::new().await?;
    let rows = [("chr1", MTHFR), ("chr2", LCT)].map(|(chrom, pos)| VcfRow::new(chrom, pos, "G", "A", "0/1"));
    let files = [("calls_vcf".to_string(), write_vcf("AR-01.vcf.gz", &rows, "AR-01")?)];
    let (facts, attached) = synthetic::with_files(&synthetic::alex_facts(), &f.e.blobs, BlobOwner::Reference, &files)?;
    {
        // the genome file names its calls file, which was not uploaded with it
        let mut c = f.e.conn().await?;
        let (_, summary) = f.e.seed(&mut c, "alex", &facts, &[]).await?;
        assert!(summary.reasons.contains_key("raw_file_missing"), "{summary:?}");
    }
    let path = f.e.dir.path().join("used.vcf");
    std::fs::write(&path, text(5, &ONE))?;
    clinvar::diff_release(&f.e.db.pool, &f.e.blobs, &path).await?;
    make_older(&f.e, true).await?;
    f.publish(5, &ONE)?;
    let start = f.state().await?;
    let waits = ("awaiting_comparison".to_string(), start.1, start.2, start.3, start.4);
    assert_eq!(start.1, Some(day(5)));
    let id = f.source(json!({})).await?.id;
    for d in [12, 19, 26] {
        f.newest(d, &UP)?;
        f.poll(id).await?;
        assert_eq!(f.state().await?, waits, "the release of day {d}");
    }
    {
        let mut c = f.e.conn().await?;
        let (_, summary) = f.e.seed(&mut c, "alex", &facts, &attached).await?;
        assert_eq!(summary.reasons.get("duplicate_facts_file"), Some(&1), "{summary:?}");
    }
    f.newest(27, &UP)?;
    f.poll(id).await?;
    assert_eq!(f.state().await?, waits, "the same file with its calls file");
    {
        let mut c = f.e.conn().await?;
        let mut again = synthetic::alex_facts();
        again["provenance"]["generated_utc"] = json!("2026-10-04T00:00:00Z");
        f.e.seed(&mut c, "alex", &again, &[]).await?;
    }
    f.newest(28, &UP)?;
    f.poll(id).await?;
    let datasets: Vec<(String, String, Option<NaiveDate>, i64)> = sqlx::query_as(
        "select d.status, d.clinvar_state, d.clinvar_compared, (select count(*) from genome_event e \
         where e.dataset_id = d.id and e.release_to = '2026-10-28') from genome_dataset d order by 1",
    )
    .fetch_all(&f.e.db.pool)
    .await?;
    let want = [
        ("current", "compared", Some(day(28)), 1),
        ("superseded", "awaiting_comparison", Some(day(5)), 0),
    ]
    .map(|(status, state, date, told)| (status.to_string(), state.to_string(), date, told));
    assert_eq!(datasets, want, "another genome file of the sample");
    Ok(())
}

/// With a mirror or a local file nothing is asked of the publisher until a person names the older file. Then it is only
/// the checksum, by the public name of the file.
#[tokio::test]
async fn a_household_with_its_own_mirror_asks_the_publisher_only_for_a_checksum_it_wants() -> R {
    let f = Fx::new().await?;
    older_app(&f.e, true, &ONE, true).await?;
    let good = f.publish(5, &ONE)?;
    let (mirror, on_mirror, asked_mirror) = serve().await?;
    put(&on_mirror, "clinvar.vcf.gz", gz(&text(12, &UP))?);
    let config = json!({"url": mirror, "allow_private": true});
    let s = f.source(config.clone()).await?;
    f.poll(s.id).await?;
    assert_eq!(f.state().await?.0, "awaiting_comparison");
    assert_eq!(names(&f.asked), Vec::<String>::new(), "the publisher was asked");
    assert_eq!(names(&asked_mirror), ["clinvar.vcf.gz"]);
    let dir = tempfile::tempdir()?;
    let file = |name: &str, data: &[u8]| -> anyhow::Result<String> {
        let path: &Path = &dir.path().join(name);
        std::fs::write(path, data)?;
        Ok(path.display().to_string())
    };
    let other = gz(&text(5, &UP))?;
    for (what, path, state, asked) in [
        (
            "the file of another day",
            file("clinvar_20261004.vcf.gz", &good)?,
            "awaiting_comparison",
            0,
        ),
        (
            "another file",
            file("clinvar_20261005.vcf.gz", &other)?,
            "awaiting_comparison",
            1,
        ),
        (
            "the published file",
            dir.path().join("clinvar_20261005.vcf.gz").display().to_string(),
            "compared",
            1,
        ),
    ] {
        if state == "compared" {
            std::fs::write(&path, &good)?;
        }
        let mut config = config.clone();
        config["older_path"] = json!(path);
        clinvar_fetch::check_config(&config).map_err(anyhow::Error::msg)?;
        {
            let mut c = f.e.conn().await?;
            sources::update_source(
                &mut c,
                s.id,
                &SourcePatch {
                    config: Some(config),
                    ..SourcePatch::default()
                },
            )
            .await?;
        }
        f.poll(s.id).await?;
        assert_eq!(f.state().await?.0, state, "{what}");
        let request = f.asked.lock().map(|a| a.join("")).unwrap_or_default().to_lowercase();
        for word in ["alex", "rivera", "900030", "mthfr", "cookie", "authorization", "?"] {
            assert!(!request.contains(word), "{what}: the request says {word}: {request}");
        }
        assert_eq!(names(&f.asked), vec!["clinvar_20261005.vcf.gz.md5"; asked], "{what}");
    }
    assert!(
        dir.path().join("clinvar_20261005.vcf.gz").exists(),
        "a file of the person is never deleted"
    );
    Ok(())
}

/// A server that answers the names in `bad` in its own way, and everything else like `f`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Fault {
    /// This status, with no file.
    Says(u16),
    /// The head promises the whole file, and the connection ends halfway.
    Cut,
    /// The head and half the file come, and then nothing more.
    Hangs,
}

async fn faulty(files: Files, asked: Asked, bad: &'static str, fault: Fault) -> anyhow::Result<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let at = format!("http://{}/weekly/clinvar.vcf.gz", listener.local_addr()?);
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let (files, asked) = (files.clone(), asked.clone());
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = request.split(' ').nth(1).unwrap_or_default();
                let name = path.rsplit('/').next().unwrap_or_default().to_string();
                let body = files
                    .lock()
                    .ok()
                    .and_then(|f| f.get(&name).cloned())
                    .unwrap_or_default();
                if let Ok(mut a) = asked.lock() {
                    a.push(request);
                }
                let status = match fault {
                    Fault::Says(status) if name == bad => status,
                    _ if body.is_empty() => 404,
                    _ => 200,
                };
                let head = format!(
                    "HTTP/1.1 {status} Made up\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    if status == 200 { body.len() } else { 0 }
                );
                let _ = s.write_all(head.as_bytes()).await;
                if status != 200 {
                    return;
                }
                if name != bad {
                    let _ = s.write_all(&body).await;
                    return;
                }
                let _ = s.write_all(&body[..body.len() / 2]).await;
                let _ = s.flush().await;
                if fault == Fault::Hangs {
                    tokio::time::sleep(std::time::Duration::from_secs(600)).await;
                }
            });
        }
    });
    Ok(at)
}

/// The older file, its checksum or the newest file does not come: the server says that it is gone or broken, the
/// connection ends halfway, or the app stops while it reads. Nothing on file changes, no downloaded part stays, and the
/// next run that gets all three tells the change once.
#[tokio::test]
async fn a_release_that_does_not_come_whole_changes_nothing_on_file() -> R {
    const OLDER: &str = "clinvar_20261005.vcf.gz";
    const SUM: &str = "clinvar_20261005.vcf.gz.md5";
    const NEWEST: &str = "clinvar.vcf.gz";
    let faults = [
        Fault::Says(404),
        Fault::Says(410),
        Fault::Says(500),
        Fault::Says(503),
        Fault::Cut,
        Fault::Hangs,
    ];
    for bad in [OLDER, SUM, NEWEST] {
        for fault in faults {
            let what = format!("{bad}: {fault:?}");
            let mut f = Fx::new().await?;
            older_app(&f.e, true, &ONE, true).await?;
            f.publish(5, &ONE)?;
            f.newest(12, &UP)?;
            let good = f.at.clone();
            f.at.url = faulty(f.files.clone(), f.asked.clone(), bad, fault).await?;
            let id = f.source(json!({})).await?.id;
            let before = f.state().await?;
            if fault == Fault::Hangs {
                // the app stops while the file comes
                let run = tokio::time::timeout(std::time::Duration::from_secs(3), f.poll(id)).await;
                assert!(run.is_err(), "{what}: the run ended by itself");
                assert!(names(&f.asked).contains(&bad.to_string()), "{what}: not asked for");
                assert_eq!(f.state().await?, before, "{what}");
            } else {
                match f.poll(id).await {
                    Ok(s) => {
                        assert_ne!(bad, NEWEST, "{what}");
                        assert_eq!(
                            (s.consecutive_failures, s.last_error.as_deref()),
                            (1, Some(WAITS_ERROR)),
                            "{what}"
                        );
                    }
                    // without the newest file the job fails, and the queue tries it again
                    Err(e) => assert!(bad == NEWEST, "{what}: {e}"),
                }
                let now = f.state().await?;
                let state = if bad == NEWEST {
                    before.0.as_str()
                } else {
                    "awaiting_comparison"
                };
                assert_eq!(now.0, state, "{what}");
                assert_eq!(
                    (now.1, now.2, now.3, now.4),
                    (before.1, before.2, before.3, before.4),
                    "{what}"
                );
            }
            let left = std::fs::read_dir(f.e.dir.path().join("blobs/tmp")).map_or(0, |d| d.count());
            assert_eq!(left, 0, "{what}: a part of a file stays");
            f.at = good;
            for _ in 0..2 {
                f.poll(id).await?;
                let now = f.state().await?;
                assert_eq!((now.0.as_str(), now.1), ("compared", Some(day(12))), "{what}");
                assert_eq!((now.2 - before.2, now.3 - before.3), (1, 1), "{what}: told once");
            }
        }
    }
    Ok(())
}

/// Several weekly releases went by between the last run of the older app and the first one of this version. What is told
/// is the difference between the two releases compared, once and dated with the later one. A change that came and went
/// between them is not told, as when a run is missed without an upgrade.
#[tokio::test]
async fn releases_missed_before_the_upgrade_are_told_as_one_change() -> R {
    for upgrade in [true, false] {
        for (what, last, told) in [("it stays", &UP, 1), ("it came and went", &ONE, 0)] {
            let what = format!("{what}, an upgrade between: {upgrade}");
            let f = Fx::new().await?;
            older_app(&f.e, true, &ONE, true).await?;
            if !upgrade {
                sqlx::query("insert into clinvar_finding_state (dataset_id, release_date, release_sha256) select id, clinvar_compared, repeat('0', 64) from genome_dataset")
                    .execute(&f.e.db.pool)
                    .await?;
            }
            f.publish(5, &ONE)?;
            for d in [12, 19] {
                f.publish(d, &UP)?;
            }
            f.newest(26, last)?;
            let id = f.source(json!({})).await?.id;
            let before = f.state().await?;
            names(&f.asked);
            f.poll(id).await?;
            let asked = names(&f.asked);
            assert_eq!(
                asked.iter().any(|n| n.contains("1012") || n.contains("1019")),
                false,
                "{what}: only the release compared last is read again: {asked:?}"
            );
            let now = f.state().await?;
            assert_eq!((now.0.as_str(), now.1), ("compared", Some(day(26))), "{what}");
            assert_eq!((now.2 - before.2, now.3 - before.3), (told, told), "{what}");
            let days: Vec<String> = sqlx::query_scalar(
                "select release_from || ' ' || release_to from genome_event where release_to > '2026-10-05'",
            )
            .fetch_all(&f.e.db.pool)
            .await?;
            assert_eq!(days, vec!["2026-10-05 2026-10-26"; usize::try_from(told)?], "{what}");
            f.newest(28, last)?;
            f.poll(id).await?;
            let again = f.state().await?;
            assert_eq!((again.2, again.3), (now.2, now.3), "{what}: told again");
        }
    }
    Ok(())
}

/// The page says of a dataset that waits that a newer genome file starts the comparisons again. That is so for every
/// cause: the older file is not to be had, the rows do not match, there are none, or there is no calls file. No later
/// release ends the last three. The new file is compared by the next run and by the one after it, and tells the class
/// that ClinVar has then. What waits is the replaced one.
#[tokio::test]
async fn another_genome_file_of_the_sample_ends_the_wait_whatever_the_cause() -> R {
    let class = [(1, MTHFR, 900_030, PLP, "MTHFR"), ONE[1]];
    for (what, calls, used, there) in [
        ("not at hand", true, &ONE[..], false),
        ("another class", true, &class, true),
        ("a record less", true, &ONE[..1], true),
        ("no rows", true, &[], true),
        ("no calls file", false, &ONE, true),
    ] {
        let f = Fx::new().await?;
        older_app(&f.e, calls, used, true).await?;
        if there {
            f.publish(5, &ONE)?;
        }
        let before = f.state().await?;
        let id = f.source(json!({})).await?.id;
        for d in [12, 19, 26] {
            f.newest(d, &UP)?;
            f.poll(id).await?;
            let now = f.state().await?;
            assert_eq!(now.0, "awaiting_comparison", "{what}, day {d}");
            assert_eq!(
                (now.1, now.2, now.3, now.4),
                (before.1, before.2, before.3, before.4),
                "{what}, day {d}"
            );
        }
        {
            let mut c = f.e.conn().await?;
            let mut files = Vec::new();
            if calls {
                let rows =
                    [("chr1", MTHFR), ("chr2", LCT)].map(|(chrom, pos)| VcfRow::new(chrom, pos, "G", "A", "0/1"));
                files.push(("calls_vcf".to_string(), write_vcf("AR-01.vcf.gz", &rows, "AR-01")?));
            }
            let mut again = synthetic::alex_facts();
            again["provenance"]["generated_utc"] = json!("2026-10-04T00:00:00Z");
            let (facts, attached) = synthetic::with_files(&again, &f.e.blobs, BlobOwner::Reference, &files)?;
            f.e.seed(&mut c, "alex", &facts, &attached).await?;
        }
        for d in [28, 29] {
            f.newest(d, &UP)?;
            f.poll(id).await?;
            let datasets: Vec<(String, String, Option<NaiveDate>)> =
                sqlx::query_as("select status, clinvar_state, clinvar_compared from genome_dataset order by 1")
                    .fetch_all(&f.e.db.pool)
                    .await?;
            let want = [
                ("current", "compared", Some(day(d))),
                ("superseded", "awaiting_comparison", Some(day(5))),
            ]
            .map(|(status, state, date)| (status.to_string(), state.to_string(), date));
            assert_eq!(datasets, want, "{what}, day {d}: the newer genome file");
        }
    }
    Ok(())
}

/// Nothing was on file for the calls of a person, and the published file has nothing for them either. The dataset goes
/// on, and news of a later release is told on its day. Two children have the same calls, and one has a finding that is
/// kept back: the only record of a release is at its variant, and nothing that a guardian sees differs.
#[tokio::test]
async fn a_dataset_without_any_record_goes_on_and_gets_later_news() -> R {
    let other = [(6, TPMT, 900_050, PLP, "TPMT"), (7, CFTR, 900_060, PLP, "CFTR")];
    let mut seen = Vec::new();
    for hidden in [true, false] {
        let f = Fx::new().await?;
        child(&f.e, true, &[], hidden).await?;
        f.publish(5, &[])?;
        let id = f.source(json!({})).await?.id;
        let mut one = Vec::new();
        for (d, rows, lines) in [(12, &[][..], 0), (19, &other[1..], 0), (26, &other, 1), (28, &other, 1)] {
            f.newest(d, rows)?;
            f.poll(id).await?;
            let now = f.state().await?;
            assert_eq!(
                (now.0.as_str(), now.1),
                ("compared", Some(day(d))),
                "day {d}, second finding {hidden}"
            );
            let sql = format!(
                "select coalesce(jsonb_agg(jsonb_build_array(e.variation_id, e.kind, e.old - 'fact_id', e.new, e.release_from, \
                 e.release_to, e.alerted) order by e.release_to), '[]') from genome_event e where not {}",
                clinvar::other_reader_sql("e", true)
            );
            let read: Value = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .fetch_one(&f.e.db.pool)
                .await?;
            assert_eq!(
                read.as_array().map(Vec::len),
                Some(lines),
                "day {d}, second finding {hidden}: {read}"
            );
            let run: Value = sqlx::query_scalar(
                "select jsonb_build_array(r.status, r.error, r.skipped, r.seen) from source_run r order by r.id desc limit 1",
            )
            .fetch_one(&f.e.db.pool)
            .await?;
            one.push((read, run, names(&f.asked)));
        }
        seen.push(one);
    }
    assert_eq!(seen[0], seen[1]);
    Ok(())
}
