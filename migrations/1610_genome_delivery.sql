-- 1610, genome delivery catalogue: what a lab delivered (sample, assay, supplier, build), every file of
-- the delivery as an immutable asset, and which imported genome datasets came from it.
--
-- A delivery is versioned: a correction inserts a new row that supersedes the old one, and every
-- revision of one delivery shares `lineage_id` (the id of its first revision). Assets and dataset links
-- hang off the lineage, so a correction never moves a file.
--
-- An asset is one of three things:
--   managed      OwnHealth holds the bytes: a document of the profile, or one file of a genome dataset
--   reference    a file stored elsewhere, under a root the install configures (OWNHEALTH_GENOME_ROOTS);
--                `storage_id` is a stable opaque id, `location_ref` ('<root>:<relative path>') never
--                leaves the owner's app
--   unavailable  reported by the supplier, not available to this install
-- Only the lifecycle and the result of the last integrity check ever change on an asset.
--
-- Deliveries, assets and dataset links share one point-in-time rule (`lifecycle::visible_sql`): a row
-- is valid at T when it was recorded by T and had not left the current view (`superseded_at`) by T.
-- So every revision, retraction and unlink sets `superseded_at`, and links are retired, never deleted.

create table genome_delivery (
  id uuid primary key default gen_random_uuid(),
  lineage_id uuid not null references genome_delivery,
  profile_id uuid not null references profile,
  sample_id text not null check (length(sample_id) between 1 and 120),
  assay text not null check (assay in ('wgs', 'wes', 'long_read', 'vcf_only', 'chip', 'chip_imputed', 'panel',
        'other')),
  supplier text not null check (length(supplier) between 1 and 200),
  build text not null check (build in ('GRCh38', 'GRCh37', 'T2T-CHM13', 'other')),
  received_on date,
  received_precision text check (received_precision in ('day', 'month', 'year')),
  revision text check (length(revision) between 1 and 80),       -- the supplier's own label: 'v2', 'rerun'
  source_ref text check (length(source_ref) between 1 and 200),  -- order or kit number as the supplier writes it
  manifest_sha256 text check (manifest_sha256 ~ '^[0-9a-f]{64}$'),
  status text not null default 'current' check (status in ('current', 'superseded', 'retracted')),
  status_reason text,
  supersedes uuid references genome_delivery,
  superseded_at timestamptz,
  src_id text not null references src,
  recorded_at timestamptz not null default now(),
  check ((received_on is null) = (received_precision is null)));
create index on genome_delivery (profile_id, lineage_id);
create unique index genome_delivery_one_current on genome_delivery (lineage_id) where status = 'current';
create unique index genome_delivery_one_successor on genome_delivery (supersedes) where supersedes is not null;
create trigger genome_delivery_lifecycle before update on genome_delivery
  for each row execute function oh_clinical_lifecycle_guard();

create table genome_asset (
  id uuid primary key default gen_random_uuid(),
  delivery_id uuid not null references genome_delivery,          -- the delivery's lineage_id
  profile_id uuid not null references profile,
  role text not null check (role in ('raw_reads', 'alignment', 'alignment_index', 'variant_calls',
        'variant_calls_index', 'gvcf', 'gvcf_index', 'sites', 'sites_index', 'rerun_calls', 'interpretation',
        'report', 'other')),
  label text check (length(label) between 1 and 200),            -- the file name as delivered
  parent_asset_id uuid references genome_asset,
  byte_size bigint check (byte_size >= 0),
  sha256 text check (sha256 ~ '^[0-9a-f]{64}$'),
  storage text not null check (storage in ('managed', 'reference', 'unavailable')),
  document_id uuid references document,
  dataset_id uuid references genome_dataset,
  dataset_file text check (dataset_file in ('facts', 'vcf', 'vcf_index', 'coverage', 'gvcf', 'gvcf_index', 'sites',
        'sites_index')),
  storage_id text check (storage_id ~ '^gs_[0-9a-f]{24}$'),
  location_ref text check (length(location_ref) between 3 and 1024),
  pipeline_version text check (length(pipeline_version) between 1 and 120),
  reference_version text check (length(reference_version) between 1 and 120),
  verification_state text not null default 'unchecked' check (verification_state in ('unchecked', 'verified',
        'size_mismatch', 'checksum_mismatch', 'missing', 'unreachable')),
  verified_at timestamptz,
  status text not null default 'current' check (status in ('current', 'retracted')),
  status_reason text,
  superseded_at timestamptz,                                     -- when it was retracted
  src_id text not null references src,
  recorded_at timestamptz not null default now(),
  check (
    (storage = 'managed' and (document_id is null) <> (dataset_id is null) and (dataset_id is null) = (dataset_file is null)
      and storage_id is null and location_ref is null)
    or (storage = 'reference' and storage_id is not null and location_ref is not null and document_id is null
      and dataset_id is null and dataset_file is null)
    or (storage = 'unavailable' and storage_id is null and location_ref is null and document_id is null
      and dataset_id is null and dataset_file is null)),
  check (storage = 'unavailable' or (byte_size is not null and sha256 is not null)),
  check (parent_asset_id is distinct from id));
create index on genome_asset (profile_id, delivery_id);

create function oh_genome_asset_guard() returns trigger language plpgsql as $$
declare
  open_cols text[] := array['status', 'status_reason', 'superseded_at', 'verification_state', 'verified_at'];
begin
  if (to_jsonb(new) - open_cols) is distinct from (to_jsonb(old) - open_cols) then
    raise exception 'genome assets are immutable: retract the asset and add a new one'
      using errcode = 'check_violation';
  end if;
  if new.status is distinct from old.status and not (old.status = 'current' and new.status = 'retracted') then
    raise exception 'lifecycle transition % -> % not allowed (table genome_asset)', old.status, new.status
      using errcode = 'check_violation';
  end if;
  if (new.status_reason is distinct from old.status_reason or new.superseded_at is distinct from old.superseded_at)
     and new.status is not distinct from old.status then
    raise exception 'status_reason and superseded_at change only with the lifecycle (table genome_asset)'
      using errcode = 'check_violation';
  end if;
  return new;
end $$;
create trigger genome_asset_immutable before update on genome_asset
  for each row execute function oh_genome_asset_guard();

create table genome_delivery_dataset (
  id uuid primary key default gen_random_uuid(),
  delivery_id uuid not null references genome_delivery,          -- the delivery's lineage_id
  dataset_id uuid not null references genome_dataset,
  profile_id uuid not null references profile,
  src_id text not null references src,
  status text not null default 'current' check (status in ('current', 'retracted')),
  status_reason text,
  superseded_at timestamptz,                                     -- when the link was removed
  recorded_at timestamptz not null default now());
create unique index genome_delivery_dataset_one_current on genome_delivery_dataset (delivery_id, dataset_id)
  where status = 'current';
create index on genome_delivery_dataset (profile_id, delivery_id);
create trigger genome_delivery_dataset_lifecycle before update on genome_delivery_dataset
  for each row execute function oh_clinical_lifecycle_guard();
