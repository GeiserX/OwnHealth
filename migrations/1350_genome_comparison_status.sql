-- 1350, MCP v2 lane G: per-dataset ClinVar comparison state, basis, and release-keyed backfill
-- (docs/design/mcp-v2.md "ClinVar status for every imported genome").
--
-- Every retained genome dataset (current or superseded, not retracted) records its own ClinVar
-- comparison state: awaiting_comparison, compared, failed, or unsupported. `clinvar_compared`
-- continues to hold the last successfully compared release date and is retained if a later release
-- fails. `clinvar_checked_release` records the latest release attempted for this dataset (including
-- failed, unsupported, or older-than-genome-file skips) so backfill is keyed by release and never
-- loops on the same release.

alter table genome_dataset
  add column clinvar_state text not null default 'awaiting_comparison'
    check (clinvar_state in ('awaiting_comparison', 'compared', 'failed', 'unsupported')),
  add column clinvar_basis text
    check (clinvar_basis in ('vcf', 'facts_only')),
  add column clinvar_checked_release date,
  add column clinvar_error text;

update genome_dataset
set clinvar_state = 'compared',
    clinvar_basis = case when vcf_blob is not null then 'vcf' else 'facts_only' end,
    clinvar_checked_release = clinvar_compared
where clinvar_compared is not null;

update genome_dataset
set clinvar_state = 'unsupported'
where clinvar_compared is null
  and build <> 'GRCh38';
