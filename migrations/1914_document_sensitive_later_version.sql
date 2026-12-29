-- A file also closes when only a later version of a record is sensitive (issue 619). The file prints the earlier value
-- of what is now a sensitive record, and the later version can have another source: a new file, or no file at all when
-- a person adds the label. So the rule follows each record read from the file to its later versions. An archive file
-- that is only cited for a record that is no lab result follows that record too. A linked lab result needs no more:
-- a correction takes its links along (1910). So does a corrected medicine with the photos of its label.
-- The versions are read each time, so this holds for records that are already on file. An ordinary later version closes
-- nothing. The other direction stays as it was: the file of a later version does not close for a label that only an
-- earlier version had.
-- Appointments, supplement plans, relatives and care directives are new in the rule. A relative of the profile's own
-- was covered only by the labels its file gave. A shared relative has no labels of its own row: the file's stand in
-- family_source_observation. "oh_held_is_sensitive" reads the labels and the restriction of a relative's row. The view
-- "family_member_access" cannot stand here: it asks this rule about the files of a shared relative.
-- "offset 0" keeps the search for the next version a step of its own, one index search for each version. Without it
-- the planner, which cannot know how few records were ever corrected, may read a whole table instead.
-- The rule has so many parts that Postgres expects a high cost and compiles it (JIT) on every call. That takes seconds
-- for each file, and the reading itself takes milliseconds. "set jit = off" holds inside this function only.
-- "create or replace" drops such a setting: a later migration that replaces the function has to repeat it.
-- The first index finds the results of a file without reading every result on file.
-- The rest of the rule is 1910's.
create index observation_document on observation (document_id) where document_id is not null;
create index note_supersedes on note (supersedes) where supersedes is not null;

create or replace function oh_document_is_sensitive(doc uuid) returns boolean language sql stable set jit = off as $$
  select
    exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from observation f where f.document_id = doc
         union all
         select f.id, cardinality(f.sensitivity) > 0 from observation f join src s on s.id = f.src_id where s.document_id = doc)
        union
        select n.id, n.sensitive from version v cross join lateral (
          select n.id, cardinality(n.sensitivity) > 0 as sensitive from observation n where n.supersedes = v.id offset 0) n)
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
        select n.id, n.sensitive from version v cross join lateral (
          select n.id, cardinality(n.sensitivity) > 0 as sensitive from condition n where n.supersedes = v.id offset 0) n)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from medication_statement f join src s on s.id = f.src_id where s.document_id = doc
         union all
         select f.id, cardinality(f.sensitivity) > 0 from archive_record_source a join src s on s.id = a.src_id
           join medication_statement f on f.id = a.record_id and f.profile_id = a.profile_id
           where s.document_id = doc and a.record_kind = 'medication_statement')
        union
        select n.id, n.sensitive from version v cross join lateral (
          select n.id, cardinality(n.sensitivity) > 0 as sensitive from medication_statement n where n.supersedes = v.id offset 0) n)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from allergy f join src s on s.id = f.src_id where s.document_id = doc
         union all
         select f.id, cardinality(f.sensitivity) > 0 from archive_record_source a join src s on s.id = a.src_id
           join allergy f on f.id = a.record_id and f.profile_id = a.profile_id
           where s.document_id = doc and a.record_kind = 'allergy')
        union
        select n.id, n.sensitive from version v cross join lateral (
          select n.id, cardinality(n.sensitivity) > 0 as sensitive from allergy n where n.supersedes = v.id offset 0) n)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from immunization f join src s on s.id = f.src_id where s.document_id = doc
         union all
         select f.id, cardinality(f.sensitivity) > 0 from archive_record_source a join src s on s.id = a.src_id
           join immunization f on f.id = a.record_id and f.profile_id = a.profile_id
           where s.document_id = doc and a.record_kind = 'immunization')
        union
        select n.id, n.sensitive from version v cross join lateral (
          select n.id, cardinality(n.sensitivity) > 0 as sensitive from immunization n where n.supersedes = v.id offset 0) n)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from procedure f join src s on s.id = f.src_id where s.document_id = doc
         union all
         select f.id, cardinality(f.sensitivity) > 0 from archive_record_source a join src s on s.id = a.src_id
           join procedure f on f.id = a.record_id and f.profile_id = a.profile_id
           where s.document_id = doc and a.record_kind = 'procedure')
        union
        select n.id, n.sensitive from version v cross join lateral (
          select n.id, cardinality(n.sensitivity) > 0 as sensitive from procedure n where n.supersedes = v.id offset 0) n)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from encounter f join src s on s.id = f.src_id where s.document_id = doc
         union all
         select f.id, cardinality(f.sensitivity) > 0 from archive_record_source a join src s on s.id = a.src_id
           join encounter f on f.id = a.record_id and f.profile_id = a.profile_id
           where s.document_id = doc and a.record_kind = 'encounter')
        union
        select n.id, n.sensitive from version v cross join lateral (
          select n.id, cardinality(n.sensitivity) > 0 as sensitive from encounter n where n.supersedes = v.id offset 0) n)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from appointment f join src s on s.id = f.src_id where s.document_id = doc
         union all
         select f.id, cardinality(f.sensitivity) > 0 from archive_record_source a join src s on s.id = a.src_id
           join appointment f on f.id = a.record_id and f.profile_id = a.profile_id
           where s.document_id = doc and a.record_kind = 'appointment')
        union
        select n.id, n.sensitive from version v cross join lateral (
          select n.id, cardinality(n.sensitivity) > 0 as sensitive from appointment n where n.supersedes = v.id offset 0) n)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from supplement_plan f join src s on s.id = f.src_id where s.document_id = doc
         union all
         select f.id, cardinality(f.sensitivity) > 0 from archive_record_source a join src s on s.id = a.src_id
           join supplement_plan f on f.id = a.record_id and f.profile_id = a.profile_id
           where s.document_id = doc and a.record_kind = 'supplement_plan')
        union
        select n.id, n.sensitive from version v cross join lateral (
          select n.id, cardinality(n.sensitivity) > 0 as sensitive from supplement_plan n where n.supersedes = v.id offset 0) n)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from note f join src s on s.id = f.src_id where s.document_id = doc)
        union
        select n.id, n.sensitive from version v cross join lateral (
          select n.id, cardinality(n.sensitivity) > 0 as sensitive from note n where n.supersedes = v.id offset 0) n)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from care_directive f join src s on s.id = f.src_id where s.document_id = doc)
        union
        select n.id, n.sensitive from version v cross join lateral (
          select n.id, cardinality(n.sensitivity) > 0 as sensitive from care_directive n where n.supersedes = v.id offset 0) n)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, oh_held_is_sensitive(to_jsonb(f)) from family_member f join src s on s.id = f.src_id where s.document_id = doc)
        union
        select n.id, n.sensitive from version v cross join lateral (
          select n.id, oh_held_is_sensitive(to_jsonb(n)) as sensitive from family_member n where n.supersedes = v.id offset 0) n)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from cycle_entry f join src s on s.id = f.src_id where s.document_id = doc)
        union
        select n.id, n.sensitive from version v cross join lateral (
          select n.id, cardinality(n.sensitivity) > 0 as sensitive from cycle_entry n where n.supersedes = v.id offset 0) n)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from cycle_interval f join src s on s.id = f.src_id where s.document_id = doc)
        union
        select n.id, n.sensitive from version v cross join lateral (
          select n.id, cardinality(n.sensitivity) > 0 as sensitive from cycle_interval n where n.supersedes = v.id offset 0) n)
      select 1 from version where sensitive)
    or exists (select 1 from cycle_source_link l join src s on s.id = l.src_id where s.document_id = doc)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, oh_dose_event_is_sensitive(f) from dose_event f join src s on s.id = f.src_id where s.document_id = doc)
        union
        select n.id, n.sensitive from version v cross join lateral (
          select n.id, oh_dose_event_is_sensitive(n) as sensitive from dose_event n where n.supersedes = v.id offset 0) n)
      select 1 from version where sensitive)
    or exists (
      with recursive version(id, sensitive) as (
        (select f.id, cardinality(f.sensitivity) > 0 from pregnancy_episode f join src s on s.id = f.src_id where s.document_id = doc)
        union
        select n.id, n.sensitive from version v cross join lateral (
          select n.id, cardinality(n.sensitivity) > 0 as sensitive from pregnancy_episode n where n.supersedes = v.id offset 0) n)
      select 1 from version where sensitive)
$$;
