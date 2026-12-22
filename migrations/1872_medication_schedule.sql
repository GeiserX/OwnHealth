-- When a medicine is taken, as structure beside the schedule as written: the days of the week and
-- the times of day ("Tuesday and Saturday, 08:00"). Nullable; the lifecycle trigger keeps it
-- immutable like every other column, so a new schedule is a new version.
--   schedule: {"days": ["tue", "sat"], "times": ["08:00"]}, either list may be empty, not both.

alter table medication_statement
  add column schedule jsonb check (schedule is null or jsonb_typeof(schedule) = 'object');

-- A server from before this column can still be running and correct a medicine: it writes the new
-- version without naming `schedule`. The default marks that insert, and the trigger puts the days and
-- times of the replaced version in its place while the schedule text stays the same, apart from the
-- space around it. New text replaces them, as it does when a person accepts a proposal. The check above
-- runs after the trigger and refuses the marker, so it is never stored. This server always names the
-- column, so a cleared schedule stays cleared. ENABLE ALWAYS: a load that turns triggers off
-- (session_replication_role = replica) gets the same default.
alter table medication_statement alter column schedule set default '"omitted"'::jsonb;

create function oh_medication_schedule_omitted() returns trigger language plpgsql as $$
begin
  new.schedule := (
    select p.schedule from public.medication_statement p
    where p.id = new.supersedes
      and btrim(coalesce(p.schedule_text, ''), E' \t\n\x0b\f\r') = btrim(coalesce(new.schedule_text, ''), E' \t\n\x0b\f\r'));
  return new;
end $$;

create trigger medication_schedule_omitted before insert on medication_statement
  for each row when (new.schedule = '"omitted"'::jsonb)
  execute function oh_medication_schedule_omitted();
alter table medication_statement enable always trigger medication_schedule_omitted;
