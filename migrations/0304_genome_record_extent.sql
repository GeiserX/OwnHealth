-- 0304, genome: where long records reach (#467, docs/design/genomics.md section 5).
--
-- A tabix index places a record by POS and END. A symbolic record sized only by SVLEN, or of unknown
-- length, is indexed at its start alone, so a lookup at a site it covers cannot find it there. The
-- import stores the extent (POS to reach) of every record of the calls VCF and the gVCF that reaches
-- past its REF bases, reference blocks excepted, and a lookup checks this list for a withheld record
-- that covers the site. The list does not depend on the withheld spans, so a change to the span files
-- never makes it stale. `chrom` is normalized (chr1, chrX, chrM). A record of unknown length reaches to
-- the largest bigint. The rows go with their dataset (on delete cascade).
--
-- extents_scanned_at is null for a dataset imported before this change: its lookups keep the old 1 Mb
-- look-back until the startup backfill has scanned it.

create table genome_record_extent (
  dataset_id uuid not null references genome_dataset on delete cascade,
  file text not null check (file in ('vcf', 'gvcf')),
  chrom text not null,
  pos bigint not null check (pos >= 1),
  reach bigint not null,
  check (reach >= pos));
create index on genome_record_extent (dataset_id, chrom, pos);

alter table genome_dataset add column extents_scanned_at timestamptz;
