-- The note writer required a live source document. Keep the source IDs from quotes whose
-- document FK was cleared before 1390 deletes the quotes. Both FKs must now be null.
create table detached_source_quote_backfill (src_id text primary key);

insert into detached_source_quote_backfill (src_id)
select distinct q.src_id
from note_quote q join src s on s.id = q.src_id
where q.document_id is null and s.document_id is null and s.kind <> 'document_region';
