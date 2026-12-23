//! Where the long records of a genome dataset reach (#467, genomics.md 5).
//!
//! A tabix index places a record by POS and END, so a symbolic record sized only by SVLEN, or of unknown
//! length, cannot be found from a site it covers. Nor can a malformed record whose INFO/END lies before
//! the end of its REF bases be found from every one of them. The import stores the extent (POS to reach)
//! of every record of the calls VCF and the gVCF that reaches past its REF bases (reference blocks
//! excepted) or whose END stops short of them, and the lookups check that list. Datasets imported before the list
//! existed, or scanned before it held the records with a short END, are scanned by a backfill.
//!
//! The scan reads each file front to back as it is stored (a sealed blob is decrypted as it is read,
//! never copied to disk) and checks its sha256 and its VCF header. Of each line it keeps only what the
//! reach depends on (CHROM, POS, the length of REF, the kind of each ALT, INFO END and SVLEN; see
//! `vcf::LineHead`), so a line of any length reads and no other field, however long, extends a record.
//! A record whose END, SVLEN or ALT list is too long to read reaches to the end of its contig, from its
//! POS; one whose POS cannot be read reaches over its whole contig. Extents go to Postgres in bounded
//! batches while the file is read.

use std::io::{self, BufRead, BufReader, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ownhealth_core::blobs::{BlobOwner, BlobStore};
use ownhealth_core::{Error, Result};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::sensitive::norm_chrom;
use crate::vcf::{LineHead, UNKNOWN_REACH};

/// Extents per insert.
const BATCH: usize = 10_000;

/// One record that an index may place too short: file, normalized chrom, POS, reach.
type Extent = (&'static str, String, i64, i64);

/// A reader that hashes what it reads.
struct Hashing<R> {
    inner: R,
    hash: Sha256,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hash.update(&buf[..n]);
        Ok(n)
    }
}

fn invalid(message: String) -> Error {
    Error::Io(io::Error::new(io::ErrorKind::InvalidData, message))
}

/// The extent of one data line, if its record reaches past its REF bases or its END stops short of them.
/// Such an extent is longer than one base: a record with one REF base is indexed at its POS at least.
fn extent_of(h: &LineHead) -> Option<(String, i64, i64)> {
    // A line a lookup can never return: fewer than 8 columns, or a CHROM that names no contig.
    // Record::parse and the lookup's contig match refuse the same lines.
    if h.cols < 8 || h.chrom_over {
        return None;
    }
    // The lookup only selects primary chromosomes. Never store an unplaceable contig as one.
    let chrom = norm_chrom(std::str::from_utf8(&h.chrom).ok()?)?;
    // A POS the scan cannot read, though the lookups might: nothing on this contig may be trusted to end
    // anywhere, so the record reaches over the whole contig.
    let Some(pos) = h.pos().filter(|p| *p >= 1) else {
        return Some((chrom, 1, UNKNOWN_REACH));
    };
    if !h.may_reach_past_ref() {
        return None;
    }
    let (end, reach) = h.end_and_reach(pos);
    let ref_end = pos.saturating_add(h.ref_len.max(1) as i64 - 1);
    // An index finds a reference block of one REF base from every site up to its END. A record with more
    // REF bases is no such block to the lookups, whatever its ALT.
    let past_ref = reach > ref_end && !h.is_block();
    let short_end = end < ref_end && ref_end > pos;
    (past_ref || short_end).then_some((chrom, pos, reach))
}

fn cancelled() -> Error {
    Error::Io(io::Error::new(io::ErrorKind::Interrupted, "extent scan cancelled"))
}

/// Reads one stored file and hands each extent to `emit`. Fails when the bytes do not hash to `sha`, are
/// not gzip, or do not hold a VCF header with its #CHROM line before the data. With `strict`, every line
/// must also pass the canonical-input rule (`MAX_LINE` and `vcf::check_plain_record`). Stops early when
/// `cancel` is signaled.
fn scan_file(
    blobs: &BlobStore,
    owner: BlobOwner,
    sha: &str,
    file: &'static str,
    strict: bool,
    cancel: &AtomicBool,
    emit: &mut dyn FnMut(Extent) -> Result<()>,
) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled());
    }
    let mut raw = BufReader::new(Hashing {
        inner: blobs.open_seek(owner, sha)?,
        hash: Sha256::new(),
    });
    let head = raw.fill_buf()?;
    if head.len() < 2 || head[..2] != [0x1f, 0x8b] {
        return Err(invalid(format!("the stored {file} is not a bgzipped VCF")));
    }
    let mut text = BufReader::new(flate2::bufread::MultiGzDecoder::new(raw));
    let mut h = LineHead::new(strict);
    let mut line = 0u64;
    let mut header_done = false;
    while !cancel.load(Ordering::Relaxed) && h.read(&mut text)? {
        line += 1;
        if strict && h.raw_over {
            return Err(Error::Invalid(format!("{file} line {line}: line exceeds 1 MiB")));
        }
        if line == 1 && !h.chrom.starts_with(b"##fileformat=VCF") {
            return Err(invalid(format!("the stored {file} has no ##fileformat line")));
        }
        if h.chrom.starts_with(b"#") {
            header_done |= h.chrom.starts_with(b"#CHROM");
            continue;
        }
        if !header_done {
            return Err(invalid(format!(
                "the stored {file} has a data line before its #CHROM line"
            )));
        }
        if strict {
            crate::vcf::check_plain_record(&h.raw)
                .map_err(|field| Error::Invalid(format!("{file} line {line}: invalid {field} value")))?;
        }
        if let Some((chrom, pos, reach)) = extent_of(&h) {
            emit((file, chrom, pos, reach))?;
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled());
    }
    if !header_done {
        return Err(invalid(format!("the stored {file} has no #CHROM header line")));
    }
    let mut raw = text.into_inner().into_inner();
    io::copy(&mut raw, &mut io::sink())?;
    if hex::encode(raw.into_inner().hash.finalize()) != sha {
        return Err(invalid(format!("the stored {file} does not match its sha256")));
    }
    Ok(())
}

/// Checks a raw VCF file (such as `chip_sites`) against the canonical-input rule in one pass.
pub(crate) fn check_plain_vcf(blobs: &BlobStore, owner: BlobOwner, sha: &str, file: &'static str) -> Result<()> {
    scan_file(blobs, owner, sha, file, true, &AtomicBool::new(false), &mut |_| Ok(()))
}

/// Extents gathered into batches for the async side.
struct Sink {
    tx: mpsc::Sender<Vec<Extent>>,
    batch: Vec<Extent>,
}

impl Sink {
    fn send(&mut self) -> Result<()> {
        let batch = std::mem::take(&mut self.batch);
        self.tx
            .blocking_send(batch)
            .map_err(|_| Error::Io(io::Error::other("the extent writer stopped")))
    }
}

/// Scans the calls VCF (`vcf`) and the gVCF (`gvcf`, blob sha256 in hex) and stores their extents for the
/// dataset in `conn`'s transaction, in batches of at most `BATCH` while the files are read. An error
/// leaves the caller's transaction to roll back. With `strict`, every line must also pass the
/// canonical-input rule.
pub(crate) async fn store_extents(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    owner: BlobOwner,
    dataset_id: Uuid,
    vcf: Option<String>,
    gvcf: Option<String>,
    strict: bool,
) -> Result<()> {
    store_extents_until(
        conn,
        blobs,
        owner,
        dataset_id,
        vcf,
        gvcf,
        strict,
        Arc::new(AtomicBool::new(false)),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn store_extents_until(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    owner: BlobOwner,
    dataset_id: Uuid,
    vcf: Option<String>,
    gvcf: Option<String>,
    strict: bool,
    cancel: Arc<AtomicBool>,
) -> Result<()> {
    let (tx, mut rx) = mpsc::channel::<Vec<Extent>>(2);
    let store = blobs.clone();
    let scan = tokio::task::spawn_blocking(move || -> Result<()> {
        let mut sink = Sink {
            tx,
            batch: Vec::with_capacity(BATCH),
        };
        for (file, sha) in [("vcf", vcf), ("gvcf", gvcf)] {
            if cancel.load(Ordering::Relaxed) {
                return Err(cancelled());
            }
            let Some(sha) = sha else { continue };
            scan_file(&store, owner, &sha, file, strict, &cancel, &mut |e| {
                sink.batch.push(e);
                if sink.batch.len() >= BATCH { sink.send() } else { Ok(()) }
            })?;
        }
        if sink.batch.is_empty() { Ok(()) } else { sink.send() }
    });
    let mut written = Ok(());
    while let Some(batch) = rx.recv().await {
        if let Err(e) = insert_extents(&mut *conn, dataset_id, &batch).await {
            written = Err(e);
            break;
        }
    }
    drop(rx);
    let scanned = scan.await.map_err(io::Error::other)?;
    written?;
    scanned
}

async fn insert_extents(conn: &mut PgConnection, dataset_id: Uuid, batch: &[Extent]) -> Result<()> {
    let files: Vec<&str> = batch.iter().map(|e| e.0).collect();
    let chroms: Vec<&str> = batch.iter().map(|e| e.1.as_str()).collect();
    let starts: Vec<i64> = batch.iter().map(|e| e.2).collect();
    let reaches: Vec<i64> = batch.iter().map(|e| e.3).collect();
    sqlx::query(
        "insert into genome_record_extent (dataset_id, file, chrom, pos, reach) select $1, f, c, p, r \
         from unnest(cast($2 as text[]), cast($3 as text[]), cast($4 as bigint[]), cast($5 as bigint[])) \
         as x(f, c, p, r)",
    )
    .bind(dataset_id)
    .bind(&files)
    .bind(&chroms)
    .bind(&starts)
    .bind(&reaches)
    .execute(conn)
    .await?;
    Ok(())
}

/// What [`backfill_record_extents`] did: datasets scanned, and datasets whose files could not be read
/// (they keep the look-back and are tried again at the next start).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Backfill {
    pub scanned: usize,
    pub failed: usize,
}

/// The version of the scan, stored with each dataset it read. Raise it when the scan stores something it did
/// not store before: each dataset an older scan read is then scanned again. 2 keeps the records with a short
/// END (#546); the scans before it stored no version.
pub(crate) const SCAN_VERSION: i32 = 2;

/// SQL: whether this version of the scan, or a newer one, read the files of `dataset` (a table or its alias).
/// An older app that still runs during an upgrade sets the time and no version, so its scan does not count (#565).
pub(crate) fn scanned_sql(dataset: &str) -> String {
    format!(
        "({dataset}.extents_scanned_at is not null and coalesce({dataset}.extents_scan_version, 0) >= {SCAN_VERSION})"
    )
}

/// A dataset the backfill may scan: current, its genome-facts document not retracted, not yet scanned by this
/// version.
fn to_scan() -> String {
    format!(
        "status = 'current' and not {} and not exists (select 1 from document doc \
         where doc.id = genome_dataset.document_id and doc.status = 'retracted')",
        scanned_sql("genome_dataset")
    )
}

/// Marks a dataset as scanned by this version. The caller read every record of its raw files.
pub(crate) const MARK_SCANNED: &str =
    "update genome_dataset set extents_scanned_at = now(), extents_scan_version = $2 where id = $1";

/// Stores the record extents of the datasets imported before the import stored them (#467), or scanned
/// by an older version of the scan ([`SCAN_VERSION`]), so their lookups stop using the 1 Mb
/// look-back. Safe to repeat and safe when two processes run it: each dataset
/// is scanned in one transaction under a per-dataset advisory lock (a process that finds it taken skips
/// the dataset), and the dataset is marked as scanned only after the files hashed and read, and only while
/// the dataset is still one to scan.
pub async fn backfill_record_extents(pool: &sqlx::PgPool, blobs: &BlobStore) -> Result<Backfill> {
    backfill_record_extents_until(pool, blobs, Arc::new(AtomicBool::new(false))).await
}

/// Like [`backfill_record_extents`], but stops between reads when `cancel` is set, rolling back
/// any in-progress dataset transaction cleanly.
pub async fn backfill_record_extents_until(
    pool: &sqlx::PgPool,
    blobs: &BlobStore,
    cancel: Arc<AtomicBool>,
) -> Result<Backfill> {
    let to_scan = to_scan();
    let todo: Vec<(Uuid, Uuid, Option<String>, Option<String>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select id, profile_id, encode(vcf_blob, 'hex'), encode(gvcf_blob, 'hex') from genome_dataset \
         where {to_scan} order by imported_at, id"
    )))
    .fetch_all(pool)
    .await?;
    let mut done = Backfill::default();
    for (dataset_id, profile_id, vcf, gvcf) in todo {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let mut tx = pool.begin().await?;
        let locked: bool = sqlx::query_scalar("select pg_try_advisory_xact_lock(467, hashtext($1))")
            .bind(dataset_id.to_string())
            .fetch_one(&mut *tx)
            .await?;
        let still: Option<i32> = if locked {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "select 1 from genome_dataset where id = $1 and {to_scan}"
            )))
            .bind(dataset_id)
            .fetch_optional(&mut *tx)
            .await?
        } else {
            None
        };
        if still.is_none() {
            continue;
        }
        sqlx::query("delete from genome_record_extent where dataset_id = $1")
            .bind(dataset_id)
            .execute(&mut *tx)
            .await?;
        let owner = BlobOwner::Profile(profile_id);
        if let Err(e) = store_extents_until(&mut tx, blobs, owner, dataset_id, vcf, gvcf, false, cancel.clone()).await {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            tracing::warn!(dataset = %dataset_id, error = %e, "could not read a genome dataset's raw files to store its record extents");
            done.failed += 1;
            continue;
        }
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let claimed = sqlx::query(sqlx::AssertSqlSafe(format!("{MARK_SCANNED} and {to_scan}")))
            .bind(dataset_id)
            .bind(SCAN_VERSION)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if claimed == 0 {
            continue;
        }
        tx.commit().await?;
        done.scanned += 1;
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcf::Record;

    fn head(line: &[u8]) -> LineHead {
        let mut h = LineHead::new(false);
        let mut r: &[u8] = line;
        assert!(h.read(&mut r).unwrap_or(false));
        h
    }

    #[test]
    fn only_the_reach_fields_decide_an_extent() {
        // A sample column of 3 MiB is skipped.
        let long_sample = format!(
            "chr19\t44908684\t.\tT\tC\t50\tPASS\t.\tGT:X\t0/1:{}\n",
            "a".repeat(3 << 20)
        );
        assert_eq!(extent_of(&head(long_sample.as_bytes())), None);
        // So is an INFO annotation of 2 MiB, or one that is no UTF-8, on an SNV.
        let long_note = format!(
            "chr17\t43100000\t.\tA\tG\t50\tPASS\tNOTE={}\tGT\t0/1\n",
            "a".repeat(2 << 20)
        );
        assert_eq!(extent_of(&head(long_note.as_bytes())), None);
        assert_eq!(
            extent_of(&head(b"chr17\t43100000\t.\tA\tG\t50\tPASS\tNOTE=\xff\xfe\tGT\t0/1\n")),
            None
        );
        // Beside a long annotation, SVLEN still sizes a deletion.
        let long_info = format!(
            "chr17\t1000\t.\tN\t<DEL>\t50\tPASS\tX={};SVLEN=-10\tGT\t0/1\n",
            "a".repeat(2 << 20)
        );
        assert_eq!(
            extent_of(&head(long_info.as_bytes())),
            Some(("chr17".into(), 1000, 1010))
        );
        // An SVLEN too long to read leaves the reach unknown.
        let long_svlen = format!(
            "chr17\t1000\t.\tN\t<DEL>\t50\tPASS\tSVLEN={}\tGT\t0/1\n",
            "1".repeat(2 << 20)
        );
        assert_eq!(
            extent_of(&head(long_svlen.as_bytes())),
            Some(("chr17".into(), 1000, UNKNOWN_REACH))
        );
        let del = b"07\t1000\t.\tN\t<DEL>\t50\tPASS\tSVLEN=-1500\tGT\t0/1\n";
        assert_eq!(extent_of(&head(del)), Some(("chr7".into(), 1000, 2500)));
        // A POS with 300 leading zeros is the same POS.
        let padded = format!(
            "chr7\t{}1000\t.\tN\t<DEL>\t50\tPASS\tSVLEN=-1500\tGT\t0/1\n",
            "0".repeat(300)
        );
        assert_eq!(extent_of(&head(padded.as_bytes())), Some(("chr7".into(), 1000, 2500)));
        // A POS that is no number reaches over its whole contig.
        assert_eq!(
            extent_of(&head(b"chr7\t10x0\t.\tA\tG\t50\tPASS\t.\tGT\t0/1\n")),
            Some(("chr7".into(), 1, UNKNOWN_REACH))
        );
        let block = b"chr1\t100\t.\tN\t<NON_REF>\t.\t.\tEND=500\tGT\t0/0\n";
        assert_eq!(extent_of(&head(block)), None);
        // A deletion with a REF of 4 bases reaches no further than its REF.
        assert_eq!(extent_of(&head(b"chr1\t100\t.\tACGT\tA\t.\t.\t.\n")), None);
    }

    #[test]
    fn an_end_short_of_the_ref_bases_is_an_extent() {
        let of = |line: &str| extent_of(&head(line.as_bytes()));
        let whole = Some(("chr1".to_string(), 100, 103));
        // END at POS, inside REF and before POS: the record still covers all of its REF.
        assert_eq!(of("chr1\t100\t.\tACGT\tA\t.\t.\tEND=100\n"), whole);
        assert_eq!(of("chr1\t100\t.\tACGT\tA\t.\t.\tEND=102\n"), whole);
        assert_eq!(of("chr1\t100\t.\tACGT\tA\t.\t.\tEND=9\n"), whole);
        // An END at the last REF base places the record right.
        assert_eq!(of("chr1\t100\t.\tACGT\tA\t.\t.\tEND=103\n"), None);
        // A REF of one base is found from its POS, whatever its END says.
        assert_eq!(of("chr1\t100\t.\tA\tG\t.\t.\tEND=9\n"), None);
        // The lookups take a record with several REF bases for no reference block, so its ALT does not matter.
        assert_eq!(of("chr1\t100\t.\tACGT\t<NON_REF>\t.\t.\tEND=100\n"), whole);
        assert_eq!(of("chr1\t100\t.\tA\t<NON_REF>\t.\t.\tEND=9\n"), None);
    }

    #[test]
    fn the_head_reads_pos_and_reach_as_the_record_parser_does() {
        let lines = [
            "chr1\t100\t.\tACGT\tA\t.\t.\t.\tGT\t0/1\n",
            "chr1\t100\t.\tN\t<NON_REF>\t.\t.\tEND=500\tGT\t0/0\r\n",
            "chr1\t100\t.\tN\t<DEL>,<DUP>\t.\t.\tSVLEN=-50,70\tGT\t0/1\n",
            "chr1\t100\t.\tN\t<DEL>,C\t.\t.\tSVLEN=-50\tGT\t0/1\n",
            "chr1\t100\t.\tN\t<DEL>\t.\t.\tSVLEN=.\tGT\t0/1\n",
            "chr1\t100\t.\tN\t<DEL>\t.\t.\tXEND=9;END=300;END=900\n",
            "chr1\t100\t.\tN\t.\t.\t.\tEND=300\n",
            "chr1\t00100\t.\tN\tN]chr17:43100000]\t.\t.\t.\n",
            "chr1\t+0100\t.\tN\t<INS>\t.\t.\tSVLEN=+20\n",
            "chr1\t0\t.\tN\t<DEL>\t.\t.\tEND=10\n",
        ];
        for line in lines {
            let rec = Record::parse(line);
            let h = head(line.as_bytes());
            let ours = h.pos().map(|p| (p, h.end_and_reach(p)));
            assert_eq!(ours, rec.as_ref().map(|r| (r.pos, (r.end, r.reach))), "{line}");
            assert_eq!(h.is_block(), rec.as_ref().is_some_and(Record::is_block), "{line}");
        }
        assert_eq!(head(b"chr1\t-007\t.\tN\tA\t.\t.\t.\n").pos(), Some(-7));
        assert_eq!(head(b"chr1\t0-7\t.\tN\tA\t.\t.\t.\n").pos(), None);
        assert_eq!(head(b"chr1\t000\t.\tN\tA\t.\t.\t.\n").pos(), Some(0));
    }
}
