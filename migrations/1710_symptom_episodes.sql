-- A symptom can recur on the same day. A date without a time stays a date.
create table symptom_episode (
  id uuid primary key default gen_random_uuid(),
  profile_id uuid not null references profile,
  symptom text not null check (length(btrim(symptom)) > 0 and char_length(symptom) <= 500),
  started_on date,
  started_at timestamptz,
  ended_on date,
  ended_at timestamptz,
  site text check (char_length(site) <= 200),
  intensity smallint check (intensity between 0 and 10),
  scale text check (char_length(scale) <= 100),
  triggers text[] check (cardinality(triggers) <= 20),
  condition_id uuid references condition,
  cycle_entry_id uuid references cycle_entry,
  note text check (char_length(note) <= 4000),
  fhir jsonb, -- received resource, used for issuer-aware import comparisons
  effective_at timestamptz,
  recorded_at timestamptz not null default now(),
  src_id text not null references src,
  accepted_by text not null default 'person'
    check (accepted_by in ('auto', 'person', 'import')),
  status text not null default 'current'
    check (status in ('provisional', 'current', 'superseded', 'retracted')),
  status_reason text,
  supersedes uuid references symptom_episode,
  superseded_at timestamptz,
  sensitivity text[] not null default '{}'
    check (sensitivity <@ array['mental_health', 'reproductive', 'sexual_health']),
  check (num_nonnulls(started_on, started_at) = 1),
  check (num_nonnulls(ended_on, ended_at) <= 1),
  check (ended_at >= started_at),
  check (coalesce(ended_on, (ended_at at time zone 'UTC')::date) >=
         coalesce(started_on, (started_at at time zone 'UTC')::date)),
  check (cycle_entry_id is null or 'reproductive' = any(sensitivity)));

create trigger symptom_episode_lifecycle before update on symptom_episode
  for each row execute function oh_clinical_lifecycle_guard();

create index symptom_episode_profile_current
  on symptom_episode (profile_id, effective_at desc, id)
  where status = 'current';
create index symptom_episode_profile_recorded
  on symptom_episode (profile_id, recorded_at desc, id);
create index symptom_episode_condition
  on symptom_episode (condition_id) where condition_id is not null;
create index symptom_episode_cycle
  on symptom_episode (cycle_entry_id) where cycle_entry_id is not null;
create unique index symptom_episode_one_successor
  on symptom_episode (supersedes) where supersedes is not null;
