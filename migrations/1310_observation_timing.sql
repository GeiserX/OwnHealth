-- Exact vs date-only measurement timing on observation (MCP v2 lane B).
-- Existing rows keep their effective_at and remain 'unspecified' until corrected.
-- Timed ('exact') rows retain the entered local calendar date and UTC offset in minutes.
-- Date-only ('date') rows retain the entered calendar date and no offset.
-- effective_dedup_key gives timed and date-only records distinct deduplication keys.

create or replace function oh_observation_dedup_key(
  p_precision text,
  p_date date,
  p_at timestamptz
) returns text language sql immutable as $$
  select case p_precision
    when 'date' then
      'date:' || lpad(extract(year from coalesce(p_date, (p_at at time zone 'UTC')::date))::int::text, 4, '0')
      || '-' || lpad(extract(month from coalesce(p_date, (p_at at time zone 'UTC')::date))::int::text, 2, '0')
      || '-' || lpad(extract(day from coalesce(p_date, (p_at at time zone 'UTC')::date))::int::text, 2, '0')
    else
      p_precision || ':' || lpad(extract(year from (p_at at time zone 'UTC'))::int::text, 4, '0')
      || '-' || lpad(extract(month from (p_at at time zone 'UTC'))::int::text, 2, '0')
      || '-' || lpad(extract(day from (p_at at time zone 'UTC'))::int::text, 2, '0')
      || 'T' || lpad(extract(hour from (p_at at time zone 'UTC'))::int::text, 2, '0')
      || ':' || lpad(extract(minute from (p_at at time zone 'UTC'))::int::text, 2, '0')
      || ':' || lpad(floor(extract(second from (p_at at time zone 'UTC')))::int::text, 2, '0')
      || '.' || lpad((extract(microseconds from (p_at at time zone 'UTC'))::bigint % 1000000)::text, 6, '0')
      || 'Z'
  end;
$$;

-- Exclude the stored generated column from the whole-row comparison in BEFORE UPDATE triggers
-- (PostgreSQL leaves NEW.<generated> undefined before generation). Its base columns stay checked.
create or replace function oh_clinical_lifecycle_guard() returns trigger language plpgsql as $$
declare
  frozen text[] := array['status', 'status_reason', 'superseded_at', 'effective_dedup_key'];
begin
  if (to_jsonb(new) - frozen) is distinct from (to_jsonb(old) - frozen) then
    raise exception 'clinical rows are immutable: insert a new version instead (table %)', tg_table_name
      using errcode = 'check_violation';
  end if;
  if new.status is distinct from old.status then
    if not (
      (old.status = 'provisional' and new.status in ('current', 'superseded', 'retracted'))
      or (old.status = 'current' and new.status in ('superseded', 'retracted'))
    ) then
      raise exception 'lifecycle transition % -> % not allowed (table %)', old.status, new.status, tg_table_name
        using errcode = 'check_violation';
    end if;
  elsif new.superseded_at is distinct from old.superseded_at
        or new.status_reason is distinct from old.status_reason then
    raise exception 'status_reason and superseded_at change only with the lifecycle (table %)', tg_table_name
      using errcode = 'check_violation';
  end if;
  return new;
end $$;

alter table observation
  add column effective_precision text not null default 'unspecified'
    check (effective_precision in ('date', 'exact', 'unspecified')),
  add column effective_date date,
  add column effective_offset_minutes smallint
    check (effective_offset_minutes is null or effective_offset_minutes between -840 and 840),
  add constraint observation_effective_timing_check check (
    (effective_precision = 'date' and effective_date is not null and effective_offset_minutes is null)
    or (effective_precision = 'exact' and effective_date is not null and effective_offset_minutes is not null)
    or (effective_precision = 'unspecified' and effective_date is null and effective_offset_minutes is null)
  ),
  add column effective_dedup_key text generated always as (
    oh_observation_dedup_key(effective_precision, effective_date, effective_at)
  ) stored;

create index observation_profile_alias_dedup
  on observation (profile_id, alias_group, effective_dedup_key)
  where superseded_at is null;
