-- 1907, genome: find when a genome file was retracted (#597, docs/design/genomics.md section 9).
--
-- A minor's guardians read that a ClinVar alert ended with the file it told them of. The access log has the instant and
-- the person. An index of these entries alone, so that a long log makes no list of alerts slow.
create index if not exists audit_event_file_retracted on audit_event (profile_id, ts)
  where tool = 'POST /api/documents/{id}/retract';
