//! Where the long records of a genome dataset reach (#467, genomics.md 5).
//!
//! A tabix index places a record by POS and END, so a symbolic record sized only by SVLEN, or of unknown
//! length, cannot be found from a site it covers. The import stores the extent (POS to reach) of every
//! record of the calls VCF and the gVCF that reaches past its REF bases, reference blocks excepted, and
//! the lookups check that list. Datasets imported before the list existed are scanned by a backfill.
//!
//! The scan reads each file front to back as it is stored (a sealed blob is decrypted as it is read,
//! never copied to disk), checks its sha256 and its VCF header, and keeps only CHROM, POS, the length of
//! REF, ALT and INFO of each line, so a line of any length reads. A record whose ALT or INFO is too long
//! to keep reaches to the end of its contig: the scan fails closed for that record, and only from its
//! POS on its own contig. Extents go to Postgres in bounded batches while the file is read.

use std::io::{self, BufRead, BufReader, Read};

use ownhealth_core::blobs::{BlobOwner, BlobStore};
use ownhealth_core::{Error, Result};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::sensitive::norm_chrom;
use crate::vcf::{UNKNOWN_REACH, end_and_reach};

/// The most ALT or INFO bytes kept of one line (1 MiB each); a longer one reaches to the end of the
/// contig.
const KEEP: usize = 1 << 20;
/// The most CHROM or POS bytes kept: a longer name or number matches no contig and no position.
const NAME: usize = 256;
/// Extents per insert.
const BATCH: usize = 10_000;

/// One record that reaches past its REF bases: file, normalized chrom, POS, reach.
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

/// The columns of one line the scan needs.
#[derive(Default)]
struct Head {
    cols: usize,
    chrom: Vec<u8>,
    pos: Vec<u8>,
    ref_len: usize,
    alt: Vec<u8>,
    info: Vec<u8>,
    /// CHROM or POS longer than `NAME`.
    bad_name: bool,
    /// ALT or INFO longer than `KEEP`.
    too_long: bool,
}

impl Head {
    /// Empty again, keeping the buffers.
    fn reset(&mut self) {
        for v in [&mut self.chrom, &mut self.pos, &mut self.alt, &mut self.info] {
            v.clear();
        }
        (self.cols, self.ref_len, self.bad_name, self.too_long) = (0, 0, false, false);
    }
}

/// Appends what fits of `seg` under `cap`; true when some did not fit.
fn keep(dst: &mut Vec<u8>, cap: usize, seg: &[u8]) -> bool {
    let room = cap.saturating_sub(dst.len());
    dst.extend_from_slice(&seg[..seg.len().min(room)]);
    seg.len() > room
}

/// Reads one line of any length into `h`; false at the end of the input.
fn read_head(r: &mut dyn BufRead, h: &mut Head) -> io::Result<bool> {
    h.reset();
    let mut col = 0;
    let mut any = false;
    loop {
        let buf = r.fill_buf()?;
        if buf.is_empty() {
            h.cols = col + 1;
            return Ok(any);
        }
        any = true;
        let cut = buf.iter().position(|&b| b == b'\t' || b == b'\n');
        let seg = &buf[..cut.unwrap_or(buf.len())];
        match col {
            0 => h.bad_name |= keep(&mut h.chrom, NAME, seg),
            1 => h.bad_name |= keep(&mut h.pos, NAME, seg),
            3 => h.ref_len = h.ref_len.saturating_add(seg.len()),
            4 => h.too_long |= keep(&mut h.alt, KEEP, seg),
            7 => h.too_long |= keep(&mut h.info, KEEP, seg),
            _ => {}
        }
        let stop = cut.map(|i| buf[i]);
        let used = seg.len() + usize::from(stop.is_some());
        r.consume(used);
        match stop {
            Some(b'\n') => {
                h.cols = col + 1;
                return Ok(true);
            }
            Some(_) => col += 1,
            None => {}
        }
    }
}

fn invalid(message: String) -> Error {
    Error::Io(io::Error::new(io::ErrorKind::InvalidData, message))
}

/// The extent of one data line, if its record reaches past its REF bases.
fn extent_of(h: &Head) -> Option<(String, i64, i64)> {
    // A record a lookup can never return: fewer than 8 columns, or a CHROM or POS that is no name or
    // number. Record::parse refuses the same lines.
    if h.cols < 8 || h.bad_name {
        return None;
    }
    let chrom = norm_chrom(std::str::from_utf8(&h.chrom).ok()?);
    let pos = std::str::from_utf8(&h.pos)
        .ok()?
        .parse::<i64>()
        .ok()
        .filter(|p| *p >= 1)?;
    fn text(b: &[u8]) -> Option<&str> {
        std::str::from_utf8(b).ok().map(|t| t.trim_end_matches('\r'))
    }
    let (Some(alt), Some(info), false) = (text(&h.alt), text(&h.info), h.too_long) else {
        // Too long, or not text: how far it reaches is unknown, so it reaches to the end of the contig.
        return Some((chrom, pos, UNKNOWN_REACH));
    };
    let block_alt = |a: &str| a == "<NON_REF>" || a == "<*>";
    if alt == "." || alt.split(',').all(block_alt) {
        return None;
    }
    // Only a symbolic ALT, END or SVLEN can reach past REF; every other line is done here.
    let symbolic = alt.split(',').any(|a| a.starts_with('<') && !block_alt(a));
    if !symbolic && !info.contains("END=") && !info.contains("SVLEN=") {
        return None;
    }
    let alts: Vec<&str> = alt.split(',').collect();
    let (_, reach) = end_and_reach(pos, h.ref_len, &alts, info);
    let ref_end = pos.saturating_add(h.ref_len.max(1) as i64 - 1);
    (reach > ref_end).then_some((chrom, pos, reach))
}

/// Reads one stored file and hands each extent to `emit`. Fails when the bytes do not hash to `sha`, are
/// not gzip, or do not hold a VCF header with its #CHROM line before the data.
fn scan_file(
    blobs: &BlobStore,
    owner: BlobOwner,
    sha: &str,
    file: &'static str,
    emit: &mut dyn FnMut(Extent) -> Result<()>,
) -> Result<()> {
    let mut raw = BufReader::new(Hashing {
        inner: blobs.open_seek(owner, sha)?,
        hash: Sha256::new(),
    });
    let head = raw.fill_buf()?;
    if head.len() < 2 || head[..2] != [0x1f, 0x8b] {
        return Err(invalid(format!("the stored {file} is not a bgzipped VCF")));
    }
    let mut text = BufReader::new(flate2::bufread::MultiGzDecoder::new(raw));
    let mut h = Head::default();
    let mut line = 0u64;
    let mut header_done = false;
    while read_head(&mut text, &mut h)? {
        line += 1;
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
        if let Some((chrom, pos, reach)) = extent_of(&h) {
            emit((file, chrom, pos, reach))?;
        }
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
/// leaves the caller's transaction to roll back.
pub(crate) async fn store_extents(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    owner: BlobOwner,
    dataset_id: Uuid,
    vcf: Option<String>,
    gvcf: Option<String>,
) -> Result<()> {
    let (tx, mut rx) = mpsc::channel::<Vec<Extent>>(2);
    let store = blobs.clone();
    let scan = tokio::task::spawn_blocking(move || -> Result<()> {
        let mut sink = Sink {
            tx,
            batch: Vec::with_capacity(BATCH),
        };
        for (file, sha) in [("vcf", vcf), ("gvcf", gvcf)] {
            let Some(sha) = sha else { continue };
            scan_file(&store, owner, &sha, file, &mut |e| {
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

/// A dataset the backfill may scan: current, its genome-facts document not retracted, not yet scanned.
const TO_SCAN: &str = "status = 'current' and extents_scanned_at is null and not exists (select 1 from \
                       document doc where doc.id = genome_dataset.document_id and doc.status = 'retracted')";

/// Stores the record extents of the datasets imported before the import stored them (#467), so their
/// lookups stop using the 1 Mb look-back. Safe to repeat and safe when two processes run it: each dataset
/// is scanned in one transaction under a per-dataset advisory lock (a process that finds it taken skips
/// the dataset), and `extents_scanned_at` is set only after the files hashed and read, and only while
/// the dataset is still one to scan.
pub async fn backfill_record_extents(pool: &sqlx::PgPool, blobs: &BlobStore) -> Result<Backfill> {
    let todo: Vec<(Uuid, Uuid, Option<String>, Option<String>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select id, profile_id, encode(vcf_blob, 'hex'), encode(gvcf_blob, 'hex') from genome_dataset \
         where {TO_SCAN} order by imported_at, id"
    )))
    .fetch_all(pool)
    .await?;
    let mut done = Backfill::default();
    for (dataset_id, profile_id, vcf, gvcf) in todo {
        let mut tx = pool.begin().await?;
        let locked: bool = sqlx::query_scalar("select pg_try_advisory_xact_lock(467, hashtext($1))")
            .bind(dataset_id.to_string())
            .fetch_one(&mut *tx)
            .await?;
        let still: Option<i32> = if locked {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "select 1 from genome_dataset where id = $1 and {TO_SCAN}"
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
        if let Err(e) = store_extents(&mut tx, blobs, owner, dataset_id, vcf, gvcf).await {
            tracing::warn!(dataset = %dataset_id, error = %e, "could not read a genome dataset's raw files to store its record extents");
            done.failed += 1;
            continue;
        }
        let claimed = sqlx::query(sqlx::AssertSqlSafe(format!(
            "update genome_dataset set extents_scanned_at = now() where id = $1 and {TO_SCAN}"
        )))
        .bind(dataset_id)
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

    fn head(line: &[u8]) -> Head {
        let mut h = Head::default();
        let mut r: &[u8] = line;
        assert!(read_head(&mut r, &mut h).unwrap_or(false));
        h
    }

    #[test]
    fn a_long_line_reads_and_an_overlong_field_reaches_to_the_end_of_its_contig() {
        // A sample column of 3 MiB is skipped.
        let long_sample = format!(
            "chr19\t44908684\t.\tT\tC\t50\tPASS\t.\tGT:X\t0/1:{}\n",
            "a".repeat(3 << 20)
        );
        assert_eq!(extent_of(&head(long_sample.as_bytes())), None);
        let del = b"07\t1000\t.\tN\t<DEL>\t50\tPASS\tSVLEN=-1500\tGT\t0/1\n";
        assert_eq!(extent_of(&head(del)), Some(("chr7".into(), 1000, 2500)));
        let long_info = format!(
            "chr17\t1000\t.\tN\t<DEL>\t50\tPASS\tX={};SVLEN=-10\tGT\t0/1\n",
            "a".repeat(KEEP)
        );
        assert_eq!(
            extent_of(&head(long_info.as_bytes())),
            Some(("chr17".into(), 1000, UNKNOWN_REACH))
        );
        let block = b"chr1\t100\t.\tN\t<NON_REF>\t.\t.\tEND=500\tGT\t0/0\n";
        assert_eq!(extent_of(&head(block)), None);
        // A deletion with a REF of 4 bases reaches no further than its REF.
        assert_eq!(extent_of(&head(b"chr1\t100\t.\tACGT\tA\t.\t.\t.\n")), None);
    }
}
