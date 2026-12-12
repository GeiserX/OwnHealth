-- Devices placed in or on the body (core-data-33): a pacemaker, an insulin pump, a joint implant.
-- One row per device, so two devices of the same model stay two records, told apart by their
-- identifier (a serial or UDI). Removal is a correction that sets removed_on; a replacement is a
-- new record. A row may link the exact version of the procedure that placed or removed it.
-- Same lifecycle and labels as every clinical record (`oh_clinical_lifecycle_guard()`).

create table device_use (
  id uuid primary key default gen_random_uuid(),
  profile_id uuid not null references profile,
  device_type text not null check (length(btrim(device_type)) > 0 and char_length(device_type) <= 200),
  manufacturer text check (manufacturer is null or char_length(manufacturer) <= 200),
  model text check (model is null or char_length(model) <= 200),
  identifier text check (identifier is null or char_length(identifier) <= 200),
  site text check (site is null or char_length(site) <= 200),
  placed_on date,
  removed_on date,
  placement_procedure_id uuid references procedure,
  removal_procedure_id uuid references procedure,
  note text check (note is null or char_length(note) <= 4000),
  fhir jsonb, -- received resource, used for issuer-aware import comparisons
  effective_at timestamptz,
  recorded_at timestamptz not null default now(),
  src_id text not null references src,
  accepted_by text not null default 'person'
    check (accepted_by in ('auto', 'person', 'import')),
  status text not null default 'current'
    check (status in ('provisional', 'current', 'superseded', 'retracted')),
  status_reason text,
  supersedes uuid references device_use,
  superseded_at timestamptz,
  sensitivity text[] not null default '{}'
    check (sensitivity <@ array['mental_health', 'reproductive', 'sexual_health']),
  check (removed_on is null or placed_on is null or removed_on >= placed_on));

create trigger device_use_lifecycle before update on device_use
  for each row execute function oh_clinical_lifecycle_guard();

create index device_use_profile_current
  on device_use (profile_id, (coalesce(placed_on, removed_on)) desc, id)
  where status = 'current';
create index device_use_profile_recorded
  on device_use (profile_id, recorded_at desc, id);
create index device_use_placement_procedure
  on device_use (placement_procedure_id)
  where placement_procedure_id is not null;
create index device_use_removal_procedure
  on device_use (removal_procedure_id)
  where removal_procedure_id is not null;
create index device_use_supersedes
  on device_use (supersedes)
  where supersedes is not null;
