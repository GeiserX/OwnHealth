//! The release that an older app compared last (genomics.md 9).
//!
//! An app from before migration 1906 kept one class per ClinVar record, for all findings together. This version reads
//! that release again and builds what each finding had. NCBI keeps the dated weekly files. Here: which releases are
//! needed, whether a file is the published one, and a legacy compatibility check of a dataset against it.

use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};

use chrono::NaiveDate;
use md5::{Digest, Md5};
use ownhealth_core::Result;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::blocking;
use crate::clinvar::{Carried, bad_file, open_text, trim_alleles, whole_release};

/// The releases at hand, each one checked ([`check`]).
pub type Older = HashMap<NaiveDate, PathBuf>;

/// Why a dataset is not compared: its last release is not at hand, or does not fit. One word for every cause.
pub const WAITS: &str = "waiting_for_older_release";

/// The name of the weekly file of a day, as NCBI publishes it.
pub fn file_name(date: NaiveDate) -> String {
    format!("clinvar_{}.vcf.gz", date.format("%Y%m%d"))
}

/// Whether an older app made the comparison with the release of `prev`.
pub(crate) async fn is_older(conn: &mut PgConnection, dataset: Uuid, prev: NaiveDate) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select not exists (select 1 from clinvar_finding_state where dataset_id = $1 and release_date = $2)",
    )
    .bind(dataset)
    .bind(prev)
    .fetch_one(conn)
    .await?)
}

/// SQL that is true when the dataset `d` was tried with the file of its last release and does not fit it, or cannot be
/// checked: it waits, and the newest release counts as checked.
pub(crate) const CANNOT: &str =
    "(d.clinvar_state = 'awaiting_comparison' and coalesce(d.clinvar_checked_release > d.clinvar_compared, false))";

/// Whether the file of its last release can still help a dataset that waits.
pub(crate) async fn needs_file(conn: &mut PgConnection, dataset: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select ($2 or d.vcf_blob is not null) and not {CANNOT} from genome_dataset d where d.id = $1"
    )))
    .bind(dataset)
    .bind(WITHOUT_CALLS_GOES_ON)
    .fetch_one(conn)
    .await?)
}

/// The releases that datasets need before they can be compared with the one of `before`. None is fetched for a dataset
/// that waits whatever the release says.
pub(crate) async fn wanted(pool: &PgPool, household: Option<Uuid>, before: NaiveDate) -> Result<BTreeSet<NaiveDate>> {
    let days: Vec<NaiveDate> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select distinct d.clinvar_compared from genome_dataset d join profile p on p.id = d.profile_id \
         where d.status in ('current', 'superseded') and d.build = 'GRCh38' and d.clinvar_compared < $1 \
         and ($2::uuid is null or p.household_id = $2) and ($3 or d.vcf_blob is not null) and not {CANNOT} \
         and not exists (select 1 from document doc where doc.id = d.document_id and doc.status = 'retracted') \
         and not exists (select 1 from clinvar_finding_state s \
         where s.dataset_id = d.id and s.release_date = d.clinvar_compared)"
    )))
    .bind(before)
    .bind(household)
    .bind(WITHOUT_CALLS_GOES_ON)
    .fetch_all(pool)
    .await?;
    Ok(days.into_iter().collect())
}

/// Check that `path` is the published release of `date`, and whole. `published`: the text of its .md5 file. The path in
/// that text is one inside NCBI, so only its last part counts.
pub fn check(path: &Path, date: NaiveDate, published: &str) -> Result<()> {
    let name = file_name(date);
    let bad = |why: &str| Err(bad_file(&name, why));
    let mut words = published.split_whitespace();
    let (Some(hash), Some(of)) = (words.next(), words.next()) else {
        return bad("its published checksum cannot be read");
    };
    let hex = hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_hexdigit());
    if !hex || of.rsplit('/').next() != Some(name.as_str()) {
        return bad("its published checksum cannot be read");
    }
    if digest_of::<Md5>(path).map_err(|e| bad_file(&name, e))? != hash.to_ascii_lowercase() {
        return bad("it is not the published file");
    }
    if !for_grch38(path).map_err(|e| bad_file(&name, e))? {
        return bad("it does not say that it is for GRCh38");
    }
    if whole_release(path)? != date {
        return bad("it is of another day");
    }
    Ok(())
}

/// The digest of a file, in hex.
pub(crate) fn digest_of<D: Digest>(path: &Path) -> std::io::Result<String> {
    let (mut file, mut sum, mut buf) = (File::open(path)?, D::new(), vec![0u8; 1 << 16]);
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hex::encode(sum.finalize()));
        }
        sum.update(&buf[..n]);
    }
}

fn for_grch38(path: &Path) -> std::io::Result<bool> {
    for line in open_text(path)?.lines() {
        let line = line?;
        if !line.starts_with("##") {
            break;
        }
        if line.starts_with("##reference=") {
            return Ok(line.contains("GRCh38"));
        }
    }
    Ok(false)
}

/// The releases needed that lie beside the file `release` under their published name, with their .md5 file. One that
/// does not pass [`check`] is not at hand.
pub async fn beside(pool: &PgPool, release: &Path, household: Option<Uuid>) -> Result<Older> {
    let mut older = Older::new();
    let path = release.to_path_buf();
    let Ok(before) = blocking(move || crate::clinvar::release_date(&path)).await else {
        // the comparison reads the file next, and says what is wrong with it
        return Ok(older);
    };
    for date in wanted(pool, household, before).await? {
        let path = release.with_file_name(file_name(date));
        let sum = release.with_file_name(format!("{}.md5", file_name(date)));
        let checked = blocking(move || {
            let published = std::fs::read_to_string(&sum).map_err(|e| bad_file(&file_name(date), e))?;
            check(&path, date, &published).map(|()| path)
        })
        .await;
        match checked {
            Ok(path) => {
                older.insert(date, path);
            }
            Err(e) => tracing::warn!(error = %e, "an older ClinVar release is not usable"),
        }
    }
    Ok(older)
}

/// A dataset without a calls file waits. `true` goes on with the published file alone (a test build only, #600).
const WITHOUT_CALLS_GOES_ON: bool = false;

/// Whether a dataset may be compared from the published file of its last release.
pub(crate) async fn fits(conn: &mut PgConnection, dataset: Uuid, calls: bool, rebuilt: &[Carried]) -> Result<bool> {
    if calls {
        same_rows(conn, dataset, rebuilt).await
    } else {
        Ok(WITHOUT_CALLS_GOES_ON)
    }
}

/// Legacy compatibility check: whether the rows that an older app kept for a dataset are the ones it would have kept from
/// this file, in both directions, with class, stars and gene, and with the
/// place if one is on file. It does not prove which file was used. An older app kept
/// the first row of each record at a called allele. No rows on
/// both sides fit too: nothing was known, so nothing was told.
///
/// Only for a dataset with a calls file, whose rows come from the calls and from nothing else.
async fn same_rows(conn: &mut PgConnection, dataset: Uuid, rebuilt: &[Carried]) -> Result<bool> {
    type Stored = (
        i64,
        Option<String>,
        String,
        i16,
        Option<i64>,
        Option<String>,
        Option<String>,
    );
    let stored: Vec<Stored> = sqlx::query_as(
        "select variation_id, gene, significance, stars, pos, ref_allele, alt_allele from clinvar_carried \
         where dataset_id = $1",
    )
    .bind(dataset)
    .fetch_all(conn)
    .await?;
    let mut first: HashMap<i64, &Carried> = HashMap::new();
    for c in rebuilt {
        first.entry(c.variation_id).or_insert(c);
    }
    let same = |(vid, gene, class, stars, pos, reference, alt): &Stored| {
        first.get(vid).is_some_and(|c| {
            let place = trim_alleles(&c.reference, &c.alt);
            // the last release kept no place
            let there = pos.is_none_or(|p| p == c.key.1)
                && reference.as_ref().is_none_or(|r| *r == place.0)
                && alt.as_ref().is_none_or(|a| *a == place.1);
            there && c.gene == *gene && c.significance == *class && c.stars == *stars
        })
    };
    Ok(stored.len() == first.len() && stored.iter().all(same))
}
