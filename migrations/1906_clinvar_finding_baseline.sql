-- 1906, genome: compare a finding that shows without what is known of a finding that is kept back (#600,
-- docs/design/genomics.md section 9).
--
-- clinvar_withdrawn_baseline holds one waiting class per ClinVar record, for all findings together. It stays as it
-- is, for the reading of a person of age. A child's guardians read a comparison of the findings that show alone. For
-- that, each finding has its own waiting class here, so no finding can replace or use up the class of another one.
create table clinvar_finding_baseline (
  dataset_id uuid not null references genome_dataset on delete cascade,
  fact_id text not null,
  variation_id bigint not null,
  significance text not null,
  stars smallint not null check (stars between 0 and 4),
  release_date date,
  primary key (dataset_id, fact_id, variation_id)
);

-- The release whose comparison wrote clinvar_finding_baseline, also when no class waits. No row, or another release
-- than genome_dataset.clinvar_compared: an app before this migration compared last, and the table says nothing.
create table clinvar_finding_state (
  dataset_id uuid primary key references genome_dataset on delete cascade,
  release_date date not null
);

-- One change can read in two ways: as the findings that show tell it, and as all findings together do. Then both are
-- on file, and this says who reads which: `minor` while the person is a minor, the other one after that. An event
-- without a row reads the same at every age.
create table genome_event_reader (
  event_id uuid primary key references genome_event on delete cascade,
  minor boolean not null
);
