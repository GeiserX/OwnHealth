-- 1903, genome: let the sensitive flag of a stored finding be raised (docs/design/genomics.md section 7).
--
-- A finding that cites a site in a sensitive gene is sensitive whatever its label says. Findings stored
-- before that rule are checked by the app when it starts, before it serves anything. A finding row is
-- immutable but for its lifecycle, so the guard has to allow that one change: false to true, on
-- genome_finding alone. Lowering the flag, or any other edit, is refused as before.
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
  if tg_table_name = 'genome_finding' then
    if new.sensitive and not old.sensitive then
      frozen := frozen || 'sensitive'::text;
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
