-- 0304 genome: the finding a ClinVar event was matched to, kept for every event the comparison tied to a
-- finding. `old.fact_id` names it only when the event had an earlier class, so an event of a first
-- comparison, or of a record new in the release, could not be tied to a finding cited by its alleles
-- alone. A withdrawal of that finding takes the event out of the history; a withdrawn sibling that cites
-- the same ClinVar record does not. Events from before read `old.fact_id` where they have one.
alter table genome_event add column fact_id text;
