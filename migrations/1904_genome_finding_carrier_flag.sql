-- 1904, genome: let the carrier flag of a stored finding follow its rule (docs/design/genomics.md section 7).
--
-- A finding that tells a child's carrier state is withheld from the child's guardians whatever category its
-- file gives it. The app checks the findings stored before that rule when it starts, and again when a finding is
-- withdrawn. The guard allows that change as it allows the one of 1903: false to true, on genome_finding alone.
--
-- A withdrawal can withhold another finding of the same file, so its restore must be able to undo that. The guard
-- allows true to false only while the transaction names, in ownhealth.genome_restored, the withdrawal it restored of
-- a finding of the same file and gene, and never for a finding the file itself calls `carrier`.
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
    if new.carrier and not old.carrier then
      frozen := frozen || 'carrier'::text;
    end if;
    if old.carrier and not new.carrier and old.category <> 'carrier' and exists (
      select 1 from genome_finding_withdrawal w
      join genome_finding f on f.profile_id = w.profile_id and f.fact_id = w.fact_id
      where w.profile_id = old.profile_id and w.restored_at is not null
        and w.id::text = current_setting('ownhealth.genome_restored', true)
        and f.dataset_id = old.dataset_id and upper(btrim(f.gene)) = upper(btrim(old.gene))
        and btrim(old.gene) <> ''
    ) then
      frozen := frozen || 'carrier'::text;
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
