-- Doses taken or skipped (core-data-28). One row per logged dose: what was scheduled, what happened,
-- and how much. A row links the exact version of a medication course it belongs to, so a later
-- change to the course never rewrites what was logged against the old one. A dose that was never
-- logged has no row: "skipped" is something a person reported, never an inference.
-- Same lifecycle and labels as every clinical record (`oh_clinical_lifecycle_guard()`).

create table dose_event (
  id uuid primary key default gen_random_uuid(),
  profile_id uuid not null references profile,
  course_id uuid references medication_statement,
  medicine text check (medicine is null or (length(btrim(medicine)) > 0 and char_length(medicine) <= 500)),
  dose_state text not null check (dose_state in ('taken', 'skipped', 'unknown')),
  scheduled_at timestamptz,
  occurred_at timestamptz,
  dose numeric check (dose is null or dose >= 0),
  unit text check (unit is null or char_length(unit) <= 50),
  route text check (route is null or char_length(route) <= 100),
  reason text check (reason is null or char_length(reason) <= 500),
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
  supersedes uuid references dose_event,
  superseded_at timestamptz,
  sensitivity text[] not null default '{}'
    check (sensitivity <@ array['mental_health', 'reproductive', 'sexual_health']),
  check (course_id is not null or medicine is not null),
  check (scheduled_at is not null or occurred_at is not null),
  check (dose_state <> 'taken' or occurred_at is not null),
  check (dose is null or unit is not null));

create trigger dose_event_lifecycle before update on dose_event
  for each row execute function oh_clinical_lifecycle_guard();

create index dose_event_profile_current
  on dose_event (profile_id, (coalesce(occurred_at, scheduled_at)) desc, id)
  where status = 'current';
create index dose_event_profile_recorded
  on dose_event (profile_id, recorded_at desc, id);
create index dose_event_course
  on dose_event (course_id)
  where course_id is not null;
create index dose_event_supersedes
  on dose_event (supersedes)
  where supersedes is not null;
