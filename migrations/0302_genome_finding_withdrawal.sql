-- 0302 genome: a person withdraws one genome finding known to be wrong (a lab artefact, a call a
-- clinical test refuted). Keyed by profile and the finding's deterministic fact id, not by row, so a
-- re-import of the same OwnGenome output keeps it withdrawn. Restoring sets restored_at; rows are never
-- deleted, so the history stays and a read as of an earlier instant sees what was then on file.

create table genome_finding_withdrawal (
  id uuid primary key default gen_random_uuid(),
  profile_id uuid not null references profile,
  fact_id text not null check (fact_id ~ '^f_[0-9a-f]{16}$'),
  reason text not null check (char_length(btrim(reason)) between 1 and 2000),
  withdrawn_by uuid references app_user,
  withdrawn_at timestamptz not null default now(),
  restored_by uuid references app_user,
  restored_at timestamptz,
  check (restored_at is null or restored_at >= withdrawn_at));

create unique index genome_finding_withdrawal_open
  on genome_finding_withdrawal (profile_id, fact_id) where restored_at is null;
create index on genome_finding_withdrawal (profile_id, fact_id, withdrawn_at);
