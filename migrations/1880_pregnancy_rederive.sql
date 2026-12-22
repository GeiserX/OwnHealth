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

-- A row judged on a pregnancy record that changed before the row was stored:
--   * it assumes no pregnancy (`ref_basis.assumed_not_pregnant`) although a recorded pregnancy
--     covers its date: a delegated reviewer normalizes without the profile's private facts;
--   * or a pregnancy that was corrected or retracted covers its date and no current one does: the
--     row may have been left unassessed for it (an import that read it before the retraction, a
--     held result accepted after it).
-- Either way the row is re-derived with the record as it is now. The trigger is the only reader of
-- the episode here, so a reviewer learns nothing from it. A re-derivation stores a new row only when
-- its judgement changed, so the job this queues for its own new row finds nothing to change.
create function oh_pregnancy_judgement_rederive() returns trigger language plpgsql as $$
declare
  day date := coalesce(new.effective_date, (new.effective_at at time zone 'UTC')::date);
  assumed boolean := coalesce(new.ref_basis ->> 'assumed_not_pregnant' = 'true', false);
  covered boolean;
  was_covered boolean;
begin
  -- A judgement made with a pregnancy read one that was already committed: a profile with none has
  -- nothing to re-derive, and its imports take no lock.
  if not assumed and not exists (select 1 from pregnancy_episode p where p.profile_id = new.profile_id) then
    return null;
  end if;
  -- An episode being written in another transaction is invisible to the writer that judged this
  -- row, and that episode's job may scan before this row commits. The lock waits for that
  -- transaction to end, so the check below sees its episode; an episode written after this lock
  -- waits for this row instead, and its job then sees it.
  perform pg_advisory_xact_lock(hashtext('pregnancy:' || new.profile_id));
  select coalesce(bool_or(p.status = 'current' and p.superseded_at is null), false),
         coalesce(bool_or(p.status <> 'current' or p.superseded_at is not null), false)
    into covered, was_covered
    from pregnancy_episode p
    where p.profile_id = new.profile_id
      and coalesce(p.start_on, p.estimated_due_on - 280) <= day
      and day <= coalesce(p.ended_on, p.estimated_due_on + 42, p.start_on + 300);
  if (assumed and covered) or (not assumed and was_covered and not covered) then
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

-- rederive reads current laboratory rows only, so a provisional row is queued when it becomes
-- current; a row with no range has nothing a pregnancy could change
create trigger observation_pregnancy_judgement_rederive after insert on observation
  for each row when (new.status = 'current' and new.category = 'laboratory'
                     and (new.ref_basis ->> 'pregnancy_range_sent' = 'true'
                          or btrim(new.printed_ref_range) <> ''))
  execute function oh_pregnancy_judgement_rederive();

create trigger observation_pregnancy_judgement_confirmed after update of status on observation
  for each row when (old.status is distinct from 'current' and new.status = 'current'
                     and new.category = 'laboratory'
                     and (new.ref_basis ->> 'pregnancy_range_sent' = 'true'
                          or btrim(new.printed_ref_range) <> ''))
  execute function oh_pregnancy_judgement_rederive();

-- An older worker still running after the upgrade claims these jobs too, and its rules read no
-- pregnancy: whatever queued the job, it would leave results judged on the general range. A worker
-- that reads the record says so in its result (`pregnancy: judged`). Without that the job is not
-- done: it goes back to the queue, and the claim's attempt is given back because nothing failed. The
-- minute's wait keeps an installation with only older workers from running it without a pause. The
-- row keeps its place in `job_dedupe` all along, so no second job can hold its key.
create function oh_rederive_not_judged() returns trigger language plpgsql as $$
begin
  new.state := 'queued';
  new.attempts := greatest(new.attempts - 1, 0);
  new.run_after := clock_timestamp() + interval '1 minute';
  new.locked_by := null;
  new.locked_until := null;
  new.finished_at := null;
  new.result := null;
  new.last_error := 'an older worker ran this job: it waits for one of the current version';
  return new;
end $$;

create trigger job_rederive_not_judged before update of state on job
  for each row when (new.kind = 'normalize.rederive' and new.state = 'done'
                     and old.state in ('queued', 'running')
                     and new.result ->> 'pregnancy' is distinct from 'judged')
  execute function oh_rederive_not_judged();

-- Pregnancies recorded before this migration queued nothing, and a result that already has the
-- current derivation version is not queued at start: each of those profiles is re-derived once.
insert into job (queue, kind, payload, dedupe_key)
select 'core', 'normalize.rederive', jsonb_build_object('profile_id', p.profile_id),
       'normalize.rederive:pregnancy:' || p.profile_id || ':1880'
from (select distinct profile_id from pregnancy_episode) p;
