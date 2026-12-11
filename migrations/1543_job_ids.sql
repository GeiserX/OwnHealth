-- A job's id no longer counts the instance's jobs (ownhealth-api imports.rs `GET /api/jobs`).
--
-- Job ids reach the people who started the jobs (an upload's answer, the jobs list, a failed job's
-- review item). Numbered in order, two ids a household saw told it how many jobs every other household
-- ran in between. An id is now a random number below 2^52 (exact in JavaScript), and the queue keeps
-- its order by the time a job was added.

create function oh_random_job_id() returns bigint language sql volatile as $$
  select ('x' || substr(replace(gen_random_uuid()::text, '-', ''), 1, 13))::bit(52)::bigint + 1
$$;
alter table job alter column id drop identity;
alter table job alter column id set default oh_random_job_id();
alter table job alter column created_at set default clock_timestamp();
drop index job_ready;
create index job_ready on job (queue, priority, created_at, id) where state = 'queued';
