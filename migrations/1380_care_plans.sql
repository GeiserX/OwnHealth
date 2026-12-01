-- Versioned appointments and supplement plans (MCP v2 lane J).
-- Both tables are clinical profile tables under oh_clinical_lifecycle_guard():
-- rows are immutable except for lifecycle transitions (current -> superseded | retracted).
-- Foreign keys to encounter and medication_statement omit ON DELETE SET NULL so profile deletion
-- retries FK order cleanly instead of firing an immutable-row update trigger.

create table appointment (
  id uuid primary key default gen_random_uuid(),
  profile_id uuid not null references profile,
  title text not null check (length(btrim(title)) > 0 and char_length(title) <= 500),
  starts_at timestamptz not null,
  ends_at timestamptz check (ends_at is null or ends_at >= starts_at),
  appointment_status text not null default 'planned'
    check (appointment_status in ('planned', 'completed', 'cancelled')),
  provider text check (provider is null or char_length(provider) <= 500),
  location text check (location is null or char_length(location) <= 500),
  prep text check (prep is null or char_length(prep) <= 4000),
  visit_id uuid references encounter,
  effective_at timestamptz,
  recorded_at timestamptz not null default now(),
  src_id text not null references src,
  accepted_by text not null default 'person'
    check (accepted_by in ('auto', 'person', 'import')),
  status text not null default 'current'
    check (status in ('provisional', 'current', 'superseded', 'retracted')),
  status_reason text,
  supersedes uuid references appointment,
  superseded_at timestamptz,
  sensitivity text[] not null default '{}'
    check (sensitivity <@ array['mental_health', 'reproductive', 'sexual_health']));

create trigger appointment_lifecycle before update on appointment
  for each row execute function oh_clinical_lifecycle_guard();

create index appointment_profile_current
  on appointment (profile_id, starts_at desc, id)
  where status = 'current';
create index appointment_profile_recorded
  on appointment (profile_id, recorded_at desc, id);
create index appointment_visit
  on appointment (visit_id)
  where visit_id is not null;
create index appointment_supersedes
  on appointment (supersedes)
  where supersedes is not null;

create table supplement_plan (
  id uuid primary key default gen_random_uuid(),
  profile_id uuid not null references profile,
  name text not null check (length(btrim(name)) > 0 and char_length(name) <= 500),
  decision text not null
    check (decision in ('planned', 'taking', 'paused', 'stopped', 'declined')),
  dose_text text check (dose_text is null or char_length(dose_text) <= 500),
  schedule_text text check (schedule_text is null or char_length(schedule_text) <= 500),
  reason_text text check (reason_text is null or char_length(reason_text) <= 500),
  starts_on date,
  ends_on date check (ends_on is null or starts_on is null or ends_on >= starts_on),
  course_id uuid references medication_statement,
  effective_at timestamptz,
  recorded_at timestamptz not null default now(),
  src_id text not null references src,
  accepted_by text not null default 'person'
    check (accepted_by in ('auto', 'person', 'import')),
  status text not null default 'current'
    check (status in ('provisional', 'current', 'superseded', 'retracted')),
  status_reason text,
  supersedes uuid references supplement_plan,
  superseded_at timestamptz,
  sensitivity text[] not null default '{}'
    check (sensitivity <@ array['mental_health', 'reproductive', 'sexual_health']));

create trigger supplement_plan_lifecycle before update on supplement_plan
  for each row execute function oh_clinical_lifecycle_guard();

create index supplement_plan_profile_current
  on supplement_plan (profile_id, recorded_at desc, id)
  where status = 'current';
create index supplement_plan_profile_recorded
  on supplement_plan (profile_id, recorded_at desc, id);
create index supplement_plan_course
  on supplement_plan (course_id)
  where course_id is not null;
create index supplement_plan_supersedes
  on supplement_plan (supersedes)
  where supersedes is not null;
