-- 1899 genome: separate the frozen ClinVar comparison baseline for exclusively-withdrawn findings
-- from clinvar_carried, so clinvar_carried always records the latest compared release's actual
-- classification (never an earlier baseline labelled with a newer release date), and withdrawn
-- baselines survive an intervening release that omits the variation.

alter table clinvar_carried
  add column chrom text,
  add column pos bigint,
  add column ref_allele text,
  add column alt_allele text;

create table clinvar_withdrawn_baseline (
  dataset_id uuid not null references genome_dataset on delete cascade,
  variation_id bigint not null,
  significance text not null,
  stars smallint not null check (stars between 0 and 4),
  release_date date,
  chrom text,
  pos bigint,
  ref_allele text,
  alt_allele text,
  primary key (dataset_id, variation_id)
);
