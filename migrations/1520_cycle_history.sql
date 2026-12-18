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
--
-- The database itself holds the two rules a writer could break: two current periods of one profile
-- never share a day (an exclusion constraint over cycle_interval_span), and a new version follows a
-- predecessor of the same profile that is already superseded, so a chain has one current version.

-- The days a period may cover, from its first day to its last possible day. An end that is not
-- known reaches the end of the start's own precision: the start day, the start month or the start
-- year. So a start known only to September covers all of September, and no other period can start
-- in it. ownhealth_core::cycle_history::period_span is the same rule for the preview.
create function cycle_interval_span(start_on date, start_precision text, end_on date)
  returns daterange language sql immutable parallel safe as $$
  select daterange(start_on, coalesce(end_on, case start_precision
      when 'year' then make_date(extract(year from start_on)::int, 12, 31)
      when 'month' then (date_trunc('month', start_on::timestamp) + interval '1 month - 1 day')::date
      else start_on end), '[]')
$$;

-- The exclusion constraint compares profile_id with = inside a GiST index.
create extension if not exists btree_gist;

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
  supersedes uuid,
  superseded_at timestamptz,
  constraint cycle_interval_end_known_check check ((end_on is null) = (end_precision is null)),
  constraint cycle_interval_order_check check (end_on is null or end_on >= start_on),
  constraint cycle_interval_id_profile_key unique (id, profile_id),
  -- a version replaces a period of the same profile, never itself
  constraint cycle_interval_supersedes_fkey foreign key (supersedes, profile_id)
    references cycle_interval (id, profile_id),
  constraint cycle_interval_supersedes_other_check check (supersedes is distinct from id),
  constraint cycle_interval_no_overlap exclude using gist (
    profile_id with =,
    cycle_interval_span(start_on, start_precision, end_on) with &&
  ) where (status = 'current')
);

create trigger cycle_interval_lifecycle before update on cycle_interval
  for each row execute function oh_clinical_lifecycle_guard();

-- A new version names a predecessor that is already superseded: the writer supersedes the old row
-- first, in the same transaction. So a chain never holds two current versions.
create function cycle_interval_successor_guard() returns trigger language plpgsql as $$
begin
  if new.supersedes is not null and not exists (
    select 1 from cycle_interval p
    where p.id = new.supersedes and p.profile_id = new.profile_id and p.status = 'superseded'
  ) then
    raise exception 'cycle_interval % must supersede a period that is already superseded', new.id
      using errcode = 'check_violation';
  end if;
  return new;
end $$;

create trigger cycle_interval_successor before insert on cycle_interval
  for each row execute function cycle_interval_successor_guard();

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

-- The original of a cycle CSV import is its own document type, so every reader that classifies
-- documents by type (ownhealth_core::documents::scope_for) gives it the cycle rule: read:records and
-- read:sensitive from one grant before anything about it shows, as for the rows it holds.
alter table document drop constraint if exists document_doc_type_check;
alter table document add constraint document_doc_type_check check (doc_type in ('lab_report',
  'imaging_report', 'discharge', 'prescription', 'genomics', 'ecg', 'other', 'wearables', 'cycle'));

-- A cycle CSV import and an ordinary document live in separate deduplication families on the same
-- profile so identical bytes can be filed once as a cycle CSV and once as an ordinary (e.g. CGM or
-- lab) document without colliding or overwriting each other's access rules.
drop index if exists document_profile_blob;
create unique index document_profile_blob
  on document (coalesce(profile_id, household_id), blob_sha256, (doc_type is not distinct from 'cycle'));
