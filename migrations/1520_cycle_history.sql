-- 1520: cycle history. Periods known only by their first and last day, and the sources that
-- corroborate a cycle record.
--
-- A cycle_interval is one period (bleeding episode) that a person reported or an earlier tracker
-- recorded without a daily log. It never stands in for a day: the daily log stays in cycle_entry
-- (migration 1320), and a day inside an interval with no cycle_entry is shown as not logged.
--
-- start_precision and end_precision say how well each end is known. For 'month' or 'year' the date
-- holds the widest bound: the first day of that month or year for the start, the last day for the
-- end. An end that is not known at all is null with a null precision. classification says how the
-- dates came to be known: 'recorded' at the time, 'reported' later from memory or another record, or
-- 'inferred' by a tool from other data.
--
-- Rows follow the clinical lifecycle (provisional -> current -> superseded or retracted) with a
-- version chain through supersedes, like cycle_entry. Both tables always carry the 'reproductive'
-- label, so every read needs read:records and read:sensitive on the same grant.

create table cycle_interval (
  id uuid primary key default gen_random_uuid(),
  profile_id uuid not null references profile(id),
  start_on date not null,
  end_on date,
  start_precision text not null default 'day'
    check (start_precision in ('day', 'month', 'year')),
  end_precision text
    check (end_precision in ('day', 'month', 'year')),
  classification text not null default 'reported'
    check (classification in ('recorded', 'reported', 'inferred')),
  src_id text not null references src(id),
  accepted_by text not null default 'person'
    check (accepted_by in ('auto', 'person', 'import')),
  recorded_at timestamptz not null default now(),
  sensitivity text[] not null default array['reproductive']
    check (
      sensitivity <@ array['mental_health', 'reproductive', 'sexual_health']
      and 'reproductive' = any(sensitivity)
    ),
  status text not null default 'current'
    check (status in ('provisional', 'current', 'superseded', 'retracted')),
  status_reason text,
  supersedes uuid references cycle_interval(id),
  superseded_at timestamptz,
  constraint cycle_interval_end_known_check check ((end_on is null) = (end_precision is null)),
  constraint cycle_interval_order_check check (end_on is null or end_on >= start_on)
);

create trigger cycle_interval_lifecycle before update on cycle_interval
  for each row execute function oh_clinical_lifecycle_guard();

create index cycle_interval_profile_start_idx
  on cycle_interval (profile_id, status, start_on desc, id desc);

create index cycle_interval_src_idx on cycle_interval (src_id);

create unique index cycle_interval_one_successor
  on cycle_interval (supersedes)
  where supersedes is not null;

create index cycle_entry_src_idx on cycle_entry (src_id);

-- A later import that says the same thing as a stored row links its source here instead of adding a
-- duplicate row. A link belongs to one row version; a correction starts a new version without it.
create table cycle_source_link (
  id uuid primary key default gen_random_uuid(),
  profile_id uuid not null references profile(id),
  entry_id uuid references cycle_entry(id),
  interval_id uuid references cycle_interval(id),
  src_id text not null references src(id),
  linked_at timestamptz not null default now(),
  constraint cycle_source_link_one_record_check check (num_nonnulls(entry_id, interval_id) = 1)
);

create unique index cycle_source_link_entry_src
  on cycle_source_link (entry_id, src_id)
  where entry_id is not null;

create unique index cycle_source_link_interval_src
  on cycle_source_link (interval_id, src_id)
  where interval_id is not null;

create index cycle_source_link_src_idx on cycle_source_link (src_id);
create index cycle_source_link_profile_idx on cycle_source_link (profile_id);
