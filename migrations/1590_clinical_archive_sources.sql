-- An existing clinical record can corroborate a second source without a new record revision.
-- Observation evidence already has observation_link.
create table archive_record_source (
  src_id text primary key references src on delete cascade,
  profile_id uuid not null references profile on delete cascade,
  record_kind text not null check (record_kind in ('condition', 'medication_statement', 'allergy',
    'immunization', 'procedure', 'encounter', 'appointment', 'supplement_plan')),
  record_id uuid not null
);
create index archive_record_source_record on archive_record_source (profile_id, record_id, record_kind);
create index src_document_page on src (document_id, page_no) where document_id is not null;
create index observation_link_source on observation_link (src_id);
create index observation_link_document on observation_link (document_id);

-- One policy input for source detail, document detail, and export. Joining the record and source
-- also stops references to an unavailable target from resolving.
create view corroborated_fact as
select l.src_id, o.profile_id, 'observation'::text as record_kind, o.id as record_id,
       o.status, o.status_reason, o.sensitivity, o.category, to_jsonb(o) as fields
from observation_link l join observation o on o.id = l.observation_id
union all
select l.src_id, l.profile_id, l.record_kind, l.record_id, f.status, f.status_reason,
       f.sensitivity, null::text, f.fields
from archive_record_source l
join lateral (
  select id, status, status_reason, sensitivity, to_jsonb(t) as fields from condition t
    where l.record_kind = 'condition' and t.id = l.record_id and t.profile_id = l.profile_id
  union all select id, status, status_reason, sensitivity, to_jsonb(t) from medication_statement t
    where l.record_kind = 'medication_statement' and t.id = l.record_id and t.profile_id = l.profile_id
  union all select id, status, status_reason, sensitivity, to_jsonb(t) from allergy t
    where l.record_kind = 'allergy' and t.id = l.record_id and t.profile_id = l.profile_id
  union all select id, status, status_reason, sensitivity, to_jsonb(t) from immunization t
    where l.record_kind = 'immunization' and t.id = l.record_id and t.profile_id = l.profile_id
  union all select id, status, status_reason, sensitivity, to_jsonb(t) from procedure t
    where l.record_kind = 'procedure' and t.id = l.record_id and t.profile_id = l.profile_id
  union all select id, status, status_reason, sensitivity, to_jsonb(t) from encounter t
    where l.record_kind = 'encounter' and t.id = l.record_id and t.profile_id = l.profile_id
  union all select id, status, status_reason, sensitivity, to_jsonb(t) from appointment t
    where l.record_kind = 'appointment' and t.id = l.record_id and t.profile_id = l.profile_id
  union all select id, status, status_reason, sensitivity, to_jsonb(t) from supplement_plan t
    where l.record_kind = 'supplement_plan' and t.id = l.record_id and t.profile_id = l.profile_id
) f on true;
