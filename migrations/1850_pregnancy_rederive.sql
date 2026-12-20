-- 1850 pregnancy re-derive: a recorded pregnancy decides which reference range judges a lab result
-- taken during it (issue 432). Adding, correcting or retracting a pregnancy episode therefore
-- queues `normalize.rederive` for its profile in the same transaction, so stored results follow the
-- episode whichever writer changed it (the Health log, MCP, a FHIR import).
--
-- The dedupe key holds the transaction id: a correction (the old version superseded, the new one
-- inserted) queues one job, and a later change never folds into a job that may already be running
-- on the state before it.

create function oh_pregnancy_rederive() returns trigger language plpgsql as $$
begin
  insert into job (queue, kind, payload, dedupe_key)
  values ('core', 'normalize.rederive', jsonb_build_object('profile_id', new.profile_id),
          'normalize.rederive:pregnancy:' || new.profile_id || ':' || txid_current())
  on conflict (dedupe_key) where state in ('queued', 'running') do nothing;
  if found then
    perform pg_notify('ownhealth_job', 'core');
  end if;
  return null;
end $$;

create trigger pregnancy_episode_rederive after insert or update on pregnancy_episode
  for each row execute function oh_pregnancy_rederive();
