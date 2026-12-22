-- 1900 a recorded pregnancy is applied when a result is read, never when it is stored (issue 517).
-- 1880 re-derived a profile's results when a pregnancy was recorded, corrected or retracted. The
-- re-derived result was a new version with a new id, so a reader without `read:sensitive` could tell
-- from the id that something private had changed. A stored judgement no longer depends on a
-- pregnancy, so nothing is queued for one, and no worker has to say that it read the record.

drop trigger pregnancy_episode_rederive on pregnancy_episode;
drop function oh_pregnancy_rederive();

drop trigger observation_pregnancy_judgement_rederive on observation;
drop trigger observation_pregnancy_judgement_confirmed on observation;
drop function oh_pregnancy_judgement_rederive();

drop trigger job_rederive_not_judged on job;
drop function oh_rederive_not_judged();

-- The jobs those triggers and 1880 queued have nothing left to do: a new normalizer version already
-- queues every profile with older results once, at start.
delete from job
where kind = 'normalize.rederive' and state = 'queued' and dedupe_key like 'normalize.rederive:pregnancy:%';
