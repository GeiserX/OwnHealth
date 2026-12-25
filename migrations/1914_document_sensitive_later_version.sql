-- A file also closes when only a later version of a record is sensitive (issue 619). The file prints the earlier value
-- of what is now a sensitive record, and the later version can have another source: a new file, or no file at all when
-- a person adds the label. So the rule follows each record read from the file to its later versions. An archive file
-- that is only cited for a record that is no lab result follows that record too. A linked lab result needs no more:
-- a correction takes its links along (1910).
-- The versions are read each time, so this holds for records that are already on file. An ordinary later version closes
-- nothing. The other direction stays as it was: the file of a later version does not close for a label that only an
-- earlier version had.
-- Appointments and supplement plans are new in the rule: an archive can cite them, and a file they were read from
-- was not closed by their label.
-- The rest of the rule is 1910's.
create or replace function oh_document_is_sensitive(doc uuid) returns boolean language sql stable as $$
  select
    exists (
      with recursive version(id, sensitive) as (
        (select o.id, cardinality(o.sensitivity) > 0 from observation o where o.document_id = doc
         union all
         select o.id, cardinality(o.sensitivity) > 0 from observation o join src s on s.id = o.src_id where s.document_id = doc)
        union
        select n.id, cardinality(n.sensitivity) > 0 from observation n join version v on n.supersedes = v.id)
      select 1 from version where sensitive)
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
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from condition f join src s on s.id = f.src_id where s.document_id = doc
         union all
         select f.id, cardinality(f.sensitivity) > 0 from archive_record_source a join src s on s.id = a.src_id
           join condition f on f.id = a.record_id and f.profile_id = a.profile_id
           where s.document_id = doc and a.record_kind = 'condition')
        union
        select n.id, cardinality(n.sensitivity) > 0 from condition n join version v on n.supersedes = v.id)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from medication_statement f join src s on s.id = f.src_id where s.document_id = doc
         union all
         select f.id, cardinality(f.sensitivity) > 0 from archive_record_source a join src s on s.id = a.src_id
           join medication_statement f on f.id = a.record_id and f.profile_id = a.profile_id
           where s.document_id = doc and a.record_kind = 'medication_statement')
        union
        select n.id, cardinality(n.sensitivity) > 0 from medication_statement n join version v on n.supersedes = v.id)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from allergy f join src s on s.id = f.src_id where s.document_id = doc
         union all
         select f.id, cardinality(f.sensitivity) > 0 from archive_record_source a join src s on s.id = a.src_id
           join allergy f on f.id = a.record_id and f.profile_id = a.profile_id
           where s.document_id = doc and a.record_kind = 'allergy')
        union
        select n.id, cardinality(n.sensitivity) > 0 from allergy n join version v on n.supersedes = v.id)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from immunization f join src s on s.id = f.src_id where s.document_id = doc
         union all
         select f.id, cardinality(f.sensitivity) > 0 from archive_record_source a join src s on s.id = a.src_id
           join immunization f on f.id = a.record_id and f.profile_id = a.profile_id
           where s.document_id = doc and a.record_kind = 'immunization')
        union
        select n.id, cardinality(n.sensitivity) > 0 from immunization n join version v on n.supersedes = v.id)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from procedure f join src s on s.id = f.src_id where s.document_id = doc
         union all
         select f.id, cardinality(f.sensitivity) > 0 from archive_record_source a join src s on s.id = a.src_id
           join procedure f on f.id = a.record_id and f.profile_id = a.profile_id
           where s.document_id = doc and a.record_kind = 'procedure')
        union
        select n.id, cardinality(n.sensitivity) > 0 from procedure n join version v on n.supersedes = v.id)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from encounter f join src s on s.id = f.src_id where s.document_id = doc
         union all
         select f.id, cardinality(f.sensitivity) > 0 from archive_record_source a join src s on s.id = a.src_id
           join encounter f on f.id = a.record_id and f.profile_id = a.profile_id
           where s.document_id = doc and a.record_kind = 'encounter')
        union
        select n.id, cardinality(n.sensitivity) > 0 from encounter n join version v on n.supersedes = v.id)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from appointment f join src s on s.id = f.src_id where s.document_id = doc
         union all
         select f.id, cardinality(f.sensitivity) > 0 from archive_record_source a join src s on s.id = a.src_id
           join appointment f on f.id = a.record_id and f.profile_id = a.profile_id
           where s.document_id = doc and a.record_kind = 'appointment')
        union
        select n.id, cardinality(n.sensitivity) > 0 from appointment n join version v on n.supersedes = v.id)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from supplement_plan f join src s on s.id = f.src_id where s.document_id = doc
         union all
         select f.id, cardinality(f.sensitivity) > 0 from archive_record_source a join src s on s.id = a.src_id
           join supplement_plan f on f.id = a.record_id and f.profile_id = a.profile_id
           where s.document_id = doc and a.record_kind = 'supplement_plan')
        union
        select n.id, cardinality(n.sensitivity) > 0 from supplement_plan n join version v on n.supersedes = v.id)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from note f join src s on s.id = f.src_id where s.document_id = doc)
        union
        select n.id, cardinality(n.sensitivity) > 0 from note n join version v on n.supersedes = v.id)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from cycle_entry f join src s on s.id = f.src_id where s.document_id = doc)
        union
        select n.id, cardinality(n.sensitivity) > 0 from cycle_entry n join version v on n.supersedes = v.id)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from cycle_interval f join src s on s.id = f.src_id where s.document_id = doc)
        union
        select n.id, cardinality(n.sensitivity) > 0 from cycle_interval n join version v on n.supersedes = v.id)
      select 1 from version where sensitive)
    or exists (select 1 from cycle_source_link l join src s on s.id = l.src_id where s.document_id = doc)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, oh_dose_event_is_sensitive(f) from dose_event f join src s on s.id = f.src_id where s.document_id = doc)
        union
        select n.id, oh_dose_event_is_sensitive(n) from dose_event n join version v on n.supersedes = v.id)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from pregnancy_episode f join src s on s.id = f.src_id where s.document_id = doc)
        union
        select n.id, cardinality(n.sensitivity) > 0 from pregnancy_episode n join version v on n.supersedes = v.id)
      select 1 from version where sensitive)
$$;
