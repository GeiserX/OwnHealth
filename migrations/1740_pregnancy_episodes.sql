-- Pregnancy episodes (core-data-30). One row per pregnancy a person records: when it started and how
-- sure that date is, the estimated due date, and later the day it ended and its outcome. A row is
-- what a person or a source stated, never an inference: nothing here is derived from cycle logs,
-- and nothing reads it to choose a pregnancy reference range.
-- Every row carries the reproductive label (the engine adds it; the check below holds it).
-- Same lifecycle and labels as every clinical record (`oh_clinical_lifecycle_guard()`).

create table pregnancy_episode (
  id uuid primary key default gen_random_uuid(),
  profile_id uuid not null references profile,
  start_on date,
  start_precision text check (start_precision in ('day', 'month', 'year')),
  estimated_due_on date,
  ended_on date,
  outcome text check (outcome in
    ('live_birth', 'miscarriage', 'termination', 'stillbirth', 'ectopic', 'other', 'unknown')),
  dating_source text check (dating_source in
    ('lmp', 'ultrasound', 'assisted_reproduction', 'clinician', 'other')),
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
  supersedes uuid references pregnancy_episode,
  superseded_at timestamptz,
  sensitivity text[] not null default '{reproductive}'
    check (sensitivity <@ array['mental_health', 'reproductive', 'sexual_health']
           and 'reproductive' = any(sensitivity)),
  check (start_on is not null or estimated_due_on is not null),
  check (start_precision is null or start_on is not null),
  check (start_precision is distinct from 'month' or extract(day from start_on) = 1),
  check (start_precision is distinct from 'year'
         or (extract(month from start_on) = 1 and extract(day from start_on) = 1)),
  check (estimated_due_on is null or start_on is null or estimated_due_on >= start_on),
  check (ended_on is null or start_on is null or ended_on >= start_on),
  check (outcome is null or ended_on is not null));

create trigger pregnancy_episode_lifecycle before update on pregnancy_episode
  for each row execute function oh_clinical_lifecycle_guard();

create index pregnancy_episode_profile_current
  on pregnancy_episode (profile_id, (coalesce(start_on, estimated_due_on, ended_on)) desc, id)
  where status = 'current';
create index pregnancy_episode_profile_recorded
  on pregnancy_episode (profile_id, recorded_at desc, id);
create index pregnancy_episode_supersedes
  on pregnancy_episode (supersedes)
  where supersedes is not null;
