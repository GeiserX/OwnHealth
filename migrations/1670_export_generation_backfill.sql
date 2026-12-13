-- An account export (Garmin, Fitbit Takeout, Strava) keeps its generation, its newest reading, in its
-- document's flags (`<kind>.latest`): of two exports holding the same reading, the later generation
-- owns it. Exports imported before that flag existed have none, and a missing generation reads as the
-- oldest, so any export uploaded afterwards, even an older one, would take their readings.
--
-- First, a Garmin day's step total imported before day totals kept their end is closed when its day is
-- over, as an import now stores it: it spans its local day. Then each export without a generation gets
-- the newest reading it still holds as one.
update wearable_sample s
   set t_end = s.t + interval '1 day'
 where s.metric = 'steps' and s.t_end is null and s.t + interval '1 day' <= now()
   and cast((s.t at time zone 'UTC') + make_interval(mins => coalesce(s.tz_offset_min, 0)) as time) = '00:00'
   and exists (select 1 from document d where d.id = s.document_id
               and jsonb_typeof(d.flags -> 'garmin') = 'object' and not ((d.flags -> 'garmin') ? 'latest'));

with missing as (
  select d.id, k.kind,
         (select max(greatest(s.t, s.t_end)) from wearable_sample s where s.document_id = d.id) as latest
  from document d
  cross join (values ('garmin'), ('fitbit_takeout'), ('strava')) as k(kind)
  where jsonb_typeof(d.flags -> k.kind) = 'object' and not ((d.flags -> k.kind) ? 'latest'))
update document d
   set flags = jsonb_set(d.flags, array[m.kind, 'latest'], to_jsonb(m.latest))
  from missing m
 where d.id = m.id and m.latest is not null;
