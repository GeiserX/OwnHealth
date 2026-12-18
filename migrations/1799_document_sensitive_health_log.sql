-- One rule for "this document is sensitive" (1394) now also reads the health log (1700): a dose
-- read from the document whose own labels, or the labels of the medication course it links (its
-- pinned version and that version's live successors), are sensitive; and a held change to a dose
-- whose earlier version is sensitive, even when the new file drops the label. These are the
-- clauses `documents::sensitive_document_sql` added for health log kinds, moved into the function
-- the shared family views call too. A new health log kind adds its table here
-- (`documents::tests::the_sql_rule_reads_every_health_log_table`).
-- A dose is sensitive by its own labels or by those of the course it links: the pinned version and
-- its successors that count (current or retracted), as `KindSpec::sensitivity_sql` reads them.
create function oh_dose_event_is_sensitive(f dose_event) returns boolean language sql stable as $$
  select cardinality(f.sensitivity) > 0
    or exists (
      with recursive versions(id, sensitivity, status, original) as (
        select pinned.id, pinned.sensitivity, pinned.status, true from medication_statement pinned
        where pinned.profile_id = f.profile_id and pinned.id = f.course_id
        union
        select next.id, next.sensitivity, next.status, false from medication_statement next
        join versions v on next.supersedes = v.id
        where next.profile_id = f.profile_id and next.status <> 'provisional'
      )
      select 1 from versions where (original or status in ('current', 'retracted')) and cardinality(sensitivity) > 0)
$$;

create or replace function oh_document_is_sensitive(doc uuid) returns boolean language sql stable as $$
  select
    exists (select 1 from observation o left join src s on s.id = o.src_id
            where (o.document_id = doc or s.document_id = doc) and cardinality(o.sensitivity) > 0)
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
    or exists (select 1 from dose_event f join src s on s.id = f.src_id where s.document_id = doc and oh_dose_event_is_sensitive(f))
    or exists (select 1 from pregnancy_episode f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
$$;
