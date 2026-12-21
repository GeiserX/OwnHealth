-- 1830 visit plan fields: what a person prepares for a visit, whether it took place, and what came of
-- it, so a visit from a scheduling tool keeps its plan and result beside the visit itself. All
-- nullable; the lifecycle trigger keeps them immutable like every other column, so a new status or
-- outcome is a new version.
--   prep:         preparation notes, as written ("bring the last lab report").
--   visit_status: planned | completed | cancelled (the words an appointment uses).
--   outcome:      what came of the visit, as written.
alter table encounter
  add column prep text,
  add column visit_status text check (visit_status in ('planned', 'completed', 'cancelled')),
  add column outcome text;
