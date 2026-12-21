-- A document moved to another profile can be deleted while the profile it left keeps its history
-- (`1320_private_records.sql` did this for `src`). The former profile's readings, review items and
-- imaging studies let go of the deleted document instead of blocking the delete.
alter table observation
  drop constraint observation_document_id_fkey,
  drop constraint observation_candidate_row_id_fkey;
alter table observation
  add constraint observation_document_id_fkey
    foreign key (document_id) references document(id) on delete set null,
  add constraint observation_candidate_row_id_fkey
    foreign key (candidate_row_id) references candidate_row(id) on delete set null;

alter table review_item
  drop constraint review_item_document_id_fkey,
  drop constraint review_item_candidate_row_id_fkey;
alter table review_item
  add constraint review_item_document_id_fkey
    foreign key (document_id) references document(id) on delete set null,
  add constraint review_item_candidate_row_id_fkey
    foreign key (candidate_row_id) references candidate_row(id) on delete set null;

alter table imaging_study
  drop constraint imaging_study_report_document_id_fkey;
alter table imaging_study
  add constraint imaging_study_report_document_id_fkey
    foreign key (report_document_id) references document(id) on delete set null;

-- Clinical rows stay immutable, with one exception for the set-null actions above: an UPDATE fired
-- by a trigger (depth > 1) may clear `observation.document_id` or `observation.candidate_row_id`
-- once the row it named no longer exists. The column goes from a value to null only, and every
-- other column must stay as it was. A direct UPDATE, or one while the row still exists, is refused.
create or replace function oh_clinical_lifecycle_guard() returns trigger language plpgsql as $$
declare
  frozen text[] := array['status', 'status_reason', 'superseded_at', 'effective_dedup_key'];
begin
  if tg_table_name = 'observation' and pg_trigger_depth() > 1 then
    if old.document_id is not null and new.document_id is null
       and not exists (select 1 from document where id = old.document_id) then
      frozen := frozen || 'document_id'::text;
    end if;
    if old.candidate_row_id is not null and new.candidate_row_id is null
       and not exists (select 1 from candidate_row where id = old.candidate_row_id) then
      frozen := frozen || 'candidate_row_id'::text;
    end if;
  end if;
  if (to_jsonb(new) - frozen) is distinct from (to_jsonb(old) - frozen) then
    raise exception 'clinical rows are immutable: insert a new version instead (table %)', tg_table_name
      using errcode = 'check_violation';
  end if;
  if new.status is distinct from old.status then
    if not (
      (old.status = 'provisional' and new.status in ('current', 'superseded', 'retracted'))
      or (old.status = 'current' and new.status in ('superseded', 'retracted'))
    ) then
      raise exception 'lifecycle transition % -> % not allowed (table %)', old.status, new.status, tg_table_name
        using errcode = 'check_violation';
    end if;
  elsif new.superseded_at is distinct from old.superseded_at
        or new.status_reason is distinct from old.status_reason then
    raise exception 'status_reason and superseded_at change only with the lifecycle (table %)', tg_table_name
      using errcode = 'check_violation';
  end if;
  return new;
end $$;
