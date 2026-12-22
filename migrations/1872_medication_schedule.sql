-- When a medicine is taken, as structure beside the schedule as written: the days of the week and
-- the times of day ("Tuesday and Saturday, 08:00"). Nullable; the lifecycle trigger keeps it
-- immutable like every other column, so a new schedule is a new version.
--   schedule: {"days": ["tue", "sat"], "times": ["08:00"]}, either list may be empty, not both.

alter table medication_statement
  add column schedule jsonb check (schedule is null or jsonb_typeof(schedule) = 'object');
