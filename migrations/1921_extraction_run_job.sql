-- 1921: the job that made an extraction run.
--
-- The counts of a finished PDF import leave out the changed values it wrote when those show to nobody
-- (`GET /api/jobs`). Every such review item names its row and every row its run, so the run says which import wrote
-- it. Before this, the time a review item was made decided, and that fits two jobs when two imports of one document
-- overlap. Only those counts read this column: no answer, card or archive shows it.
--
-- Not a foreign key: a job that is deleted one day would otherwise turn a known run into one nobody knows.
alter table extraction_run add column job_id bigint;

-- The runs from before: a run belongs to the one import of its document that was open when it started. A job that has
-- not finished counts as open until now. A job starts only after the transaction that queued it has ended, so it is
-- always older than its run: a job of the same instant was queued by the import that made the run, for the pages it
-- sent to OCR. With two such jobs, or none, the run stays without one, and the import it was made for shows no counts.
-- The same holds when the only such job never started. Beside another job that one still counts, as nothing is certain
-- then.
update extraction_run r set job_id = only_one.job
from (
  select made.id as run, min(j.id) as job
  from extraction_run made
  join job j on j.kind in ('import.pdf', 'ocr.document') and j.payload->>'document_id' = made.document_id::text
    and made.started_at > j.created_at and (j.finished_at is null or made.started_at <= j.finished_at)
  where made.extractor <> 'agent'
  group by made.id
  having count(*) = 1 and min(j.attempts) > 0
) only_one
where only_one.run = r.id;
