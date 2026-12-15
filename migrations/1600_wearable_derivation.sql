-- Imported daily values have an original document and revision history independent of raw samples.
create table wearable_derivation (
  id uuid primary key default gen_random_uuid(),
  profile_id uuid not null references profile,
  source_id smallint not null references wearable_source,
  document_id uuid not null references document on delete cascade,
  method_key text not null,
  method_version text not null,
  config_digest text check (config_digest ~ '^[0-9a-f]{64}$'),
  timezone text not null,
  boundary text not null check (boundary in ('day', 'night')),
  providers text[] not null,
  sensitive boolean not null,
  created_at timestamptz not null default now(),
  unique nulls not distinct (profile_id, source_id, method_key, method_version, config_digest, timezone, boundary),
  unique (id, profile_id)
);
create index wearable_derivation_document on wearable_derivation (document_id);
create table wearable_derived_day (
  id uuid primary key default gen_random_uuid(),
  profile_id uuid not null,
  derivation_id uuid not null,
  metric text not null,
  local_date date not null,
  statistic text not null check (statistic in ('mean', 'median', 'sum')),
  value_numeric double precision check (value_numeric >= 0 and value_numeric < 'Infinity'::float8),
  unit text not null,
  sample_count integer check (sample_count >= 0),
  coverage double precision check (coverage between 0 and 1),
  quality text not null check (quality in ('supplied', 'corrected')),
  source_row integer not null check (source_row >= 2),
  src_id text not null references src,
  status text not null default 'current' check (status in ('current', 'superseded')),
  status_reason text,
  supersedes uuid references wearable_derived_day,
  recorded_at timestamptz not null default now(),
  superseded_at timestamptz,
  starts_at timestamptz not null,
  ends_at timestamptz not null check (ends_at > starts_at),
  foreign key (derivation_id, profile_id) references wearable_derivation (id, profile_id) on delete cascade
);
create unique index wearable_derived_day_current
  on wearable_derived_day (derivation_id, metric, statistic, local_date) where status = 'current';
create index wearable_derived_day_src on wearable_derived_day (src_id);
-- A day changes only by a new revision: an update may move status, status_reason and superseded_at only.
create trigger wearable_derived_day_lifecycle before update on wearable_derived_day
  for each row execute function oh_clinical_lifecycle_guard();

alter table import_transfer drop constraint import_transfer_kind_check;
alter table import_transfer add constraint import_transfer_kind_check
  check (kind in ('document', 'wearables', 'genome', 'wearable_derived_import'));
