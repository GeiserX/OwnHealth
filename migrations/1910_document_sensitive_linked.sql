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

-- Up to 1.0.6 a corrected result did not take over the links of the version it replaced, so a copy linked before a
-- correction cites only the old version and would miss a label the correction added. Give every later version the
-- links of the earlier ones, as a correction does now (carry_observation_links).
--
-- A server of an older version may be storing a correction right now, and the insert reads only what was committed
-- before it started. So this waits for every open transaction that writes results or links, and no other starts until
-- the update is done. Reads go on. A weaker lock would not do: a writer that has locked the old version but not
-- stored the new one yet would wait for this transaction, while the insert waits for that row.
-- A version that an older server stores after this update still lacks the links: stop older servers first.
lock table observation in exclusive mode;

with recursive carried(observation_id, src_id, document_id, linked_at) as (
  select observation_id, src_id, document_id, linked_at from observation_link
  union
  select o.id, c.src_id, c.document_id, c.linked_at
  from carried c join observation o on o.supersedes = c.observation_id)
insert into observation_link (observation_id, src_id, document_id, linked_at)
select observation_id, src_id, document_id, linked_at from carried
on conflict do nothing;
