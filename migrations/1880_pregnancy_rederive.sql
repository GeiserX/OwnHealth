-- 1880 pregnancy re-derive: a recorded pregnancy decides which reference range judges a lab result
-- taken during it (issue 432). Adding, correcting or retracting a pregnancy episode therefore
-- queues `normalize.rederive` for its profile in the same transaction, so stored results follow the
-- episode whichever writer changed it (the Health log, MCP, a FHIR import).
--
-- The dedupe key holds the transaction id: a correction (the old version superseded, the new one
-- inserted) queues one job, and a later change never folds into a job that may already be running
-- on the state before it.

create function oh_pregnancy_rederive() returns trigger language plpgsql as $$
begin
  -- held to commit: a result stored meanwhile waits for this episode (below)
  perform pg_advisory_xact_lock(hashtext('pregnancy:' || new.profile_id));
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

-- A row stored while assuming no pregnancy (`ref_basis.assumed_not_pregnant`) although a recorded
-- pregnancy covers its date: a delegated reviewer normalizes without the profile's private facts,
-- so the row is re-derived with them, in the same way. The trigger is the only reader of the
-- episode here, so the reviewer learns nothing from it.
create function oh_assumed_not_pregnant_rederive() returns trigger language plpgsql as $$
begin
  -- An episode being written in another transaction is invisible to the writer that judged this
  -- row, and that episode's job may scan before this row commits. The lock waits for that
  -- transaction to end, so the check below sees its episode; an episode written after this lock
  -- waits for this row instead, and its job then sees it.
  perform pg_advisory_xact_lock(hashtext('pregnancy:' || new.profile_id));
  if exists (select 1 from pregnancy_episode p where p.profile_id = new.profile_id
               and p.status = 'current' and p.superseded_at is null
               and coalesce(p.start_on, p.estimated_due_on - 280) <= coalesce(new.effective_date, (new.effective_at at time zone 'UTC')::date)
               and coalesce(new.effective_date, (new.effective_at at time zone 'UTC')::date) <= coalesce(p.ended_on, p.estimated_due_on + 42, p.start_on + 300)) then
    insert into job (queue, kind, payload, dedupe_key)
    values ('core', 'normalize.rederive', jsonb_build_object('profile_id', new.profile_id),
            'normalize.rederive:pregnancy:' || new.profile_id || ':' || txid_current())
    on conflict (dedupe_key) where state in ('queued', 'running') do nothing;
    if found then
      perform pg_notify('ownhealth_job', 'core');
    end if;
  end if;
  return null;
end $$;

-- rederive reads current rows only, so a provisional row is queued when it becomes current
create trigger observation_assumed_not_pregnant_rederive after insert on observation
  for each row when (new.status = 'current'
                     and new.ref_basis ->> 'assumed_not_pregnant' = 'true')
  execute function oh_assumed_not_pregnant_rederive();

create trigger observation_assumed_not_pregnant_confirmed after update of status on observation
  for each row when (old.status is distinct from 'current' and new.status = 'current'
                     and new.ref_basis ->> 'assumed_not_pregnant' = 'true')
  execute function oh_assumed_not_pregnant_rederive();
