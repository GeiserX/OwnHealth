-- 1906, genome: compare a finding that shows without what is known of a finding that is kept back (#600,
-- docs/design/genomics.md section 9).
--
-- clinvar_withdrawn_baseline holds one waiting class per ClinVar record, for all findings together. It stays as it
-- is, for the reading of a person of age. A child's guardians read a comparison of the findings that show alone. For
-- that, each finding has its own waiting class here, so no finding can replace or use up the class of another one.
-- variation_id 0: the finding names no record, and which one it had is not known.
create table clinvar_finding_baseline (
  dataset_id uuid not null references genome_dataset on delete cascade,
  fact_id text not null,
  variation_id bigint not null,
  significance text not null,
  stars smallint not null check (stars between 0 and 4),
  release_date date,
  primary key (dataset_id, fact_id, variation_id)
);

-- Each release that an app with this migration compared, also when no class waits and nothing changed. No row for
-- genome_dataset.clinvar_compared: an older app compared last, and clinvar_finding_baseline says nothing.
create table clinvar_finding_state (
  dataset_id uuid not null references genome_dataset on delete cascade,
  release_date date not null,
  -- the digest of the file that was read, so a later version can prove which one it was
  release_sha256 text not null check (release_sha256 ~ '^[0-9a-f]{64}$'),
  primary key (dataset_id, release_date)
);

-- Who reads an event of such a release. One change can read in two ways: as the findings that show tell it, and as
-- all findings together do. Then both are on file: `minor` true is read while the person is a minor, false after
-- that. Null: the event reads the same at every age. Every event of a release in clinvar_finding_state has a row
-- here. One without it is a fault, and no guardian reads it.
create table genome_event_reader (
  event_id uuid primary key references genome_event on delete cascade,
  minor boolean
);

-- The last release had this record at more than one row, with different classes. The snapshot keeps one of them, and
-- it says something only of a finding at the variant of that row. An older app writes no value and means false.
alter table clinvar_carried add column if not exists conflicting boolean not null default false;

-- The findings that cite a place or a record, looked up for each event a minor's guardian reads
-- (withdrawal::supported_sql). A minor can have thousands of events of the raw calls alone.
-- Without fastupdate, because each lookup would read the list of the rows not yet sorted in.
-- Dropped first, so an index of the same name with another definition cannot stay.
drop index if exists genome_finding_variants;
create index genome_finding_variants on genome_finding using gin ((fact -> 'variants') jsonb_path_ops)
  with (fastupdate = off);
