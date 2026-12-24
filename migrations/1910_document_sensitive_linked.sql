-- A second copy of a report stores no result of its own when the first copy already holds it: the result gets
-- one more source (observation_link). The second file prints the value all the same, so a sensitive result closes
-- it as it closes the first (issue 614). A linked result counts whatever its status, like a result of the
-- document itself: a corrected or retracted value is still printed in the file.
-- The rest of the rule is 1801's.
create or replace function oh_document_is_sensitive(doc uuid) returns boolean language sql stable as $$
  select
    exists (select 1 from observation o left join src s on s.id = o.src_id
            where (o.document_id = doc or s.document_id = doc) and cardinality(o.sensitivity) > 0)
    or exists (select 1 from observation_link l join observation o on o.id = l.observation_id
               where l.document_id = doc and cardinality(o.sensitivity) > 0)
    or exists (select 1 from src s join observation_link l on l.src_id = s.id join observation o on o.id = l.observation_id
               where s.document_id = doc and cardinality(o.sensitivity) > 0)
    or exists (select 1 from review_item r where r.document_id = doc and (
         oh_held_is_sensitive(r.payload->'observation')
      or oh_held_is_sensitive(r.payload->'record')
      or oh_held_is_sensitive(r.payload->'member')
      or (r.payload->>'projection' = 'health_log' and r.payload->>'record_kind' = 'dose_event'
          and exists (select 1 from dose_event f where f.profile_id = r.profile_id
                      and f.id::text = r.payload->>'supersedes' and oh_dose_event_is_sensitive(f)))))
    or exists (select 1 from medication_label l join medication_statement m on m.id = l.medication_id
               where l.document_id = doc and cardinality(m.sensitivity) > 0)
    or exists (select 1 from document u where u.id = doc
               and (u.flags->'unprojected' is not null or u.flags->'sensitive' is not null))
    or exists (select 1 from family_source_observation fo where fo.document_id = doc
               and jsonb_typeof(fo.facts->'sensitivity') = 'array' and jsonb_array_length(fo.facts->'sensitivity') > 0)
    or exists (select 1 from condition f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
    or exists (select 1 from medication_statement f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
    or exists (select 1 from allergy f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
    or exists (select 1 from immunization f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
    or exists (select 1 from procedure f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
    or exists (select 1 from encounter f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
    or exists (select 1 from note f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
    or exists (select 1 from cycle_entry f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
    or exists (select 1 from cycle_interval f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
    or exists (select 1 from cycle_source_link l join src s on s.id = l.src_id where s.document_id = doc)
    or exists (select 1 from dose_event f join src s on s.id = f.src_id where s.document_id = doc and oh_dose_event_is_sensitive(f))
    or exists (select 1 from pregnancy_episode f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
$$;
