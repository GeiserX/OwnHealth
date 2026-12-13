-- An account export (Garmin, Fitbit Takeout, Strava) keeps its generation, its newest reading, in its
-- document's flags (`<kind>.latest`): of two exports holding the same reading, the later generation
-- owns it. Exports imported before that flag existed have none, and a missing generation reads as the
-- oldest, so any export uploaded afterwards, even an older one, would take their readings. Give each
-- such export the newest reading it still holds as its generation.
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
