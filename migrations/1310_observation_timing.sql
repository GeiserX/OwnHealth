-- Exact vs date-only measurement timing on observation (MCP v2 lane B).
-- Existing rows keep their effective_at and remain 'unspecified' until corrected.
-- Timed ('exact') rows retain the entered local calendar date and UTC offset in minutes.
-- Date-only ('date') rows retain the entered calendar date and no offset.
-- effective_dedup_key gives timed and date-only records distinct deduplication keys.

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
    case effective_precision
      when 'date' then 'date:' || to_char(coalesce(effective_date, (effective_at at time zone 'UTC')::date), 'YYYY-MM-DD')
      when 'exact' then 'exact:' || to_char(effective_at at time zone 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"')
      else 'unspecified:' || to_char(effective_at at time zone 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"')
    end
  ) stored;

create index observation_profile_alias_dedup
  on observation (profile_id, alias_group, effective_dedup_key)
  where superseded_at is null;
