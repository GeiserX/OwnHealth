-- Keep citation handles after a document is deleted, but forget what the document contributed.
alter table src add column document_detached boolean not null default false;

alter table src drop constraint src_document_region_page_check;
-- Before 1320, a document-region source always needed a document. Backfill any detached
-- regions from databases that have already applied 1320.
update src
set document_detached = true, label = null, page_no = null, bbox = null,
    import_ref = null, extraction_run_id = null, candidate_row_id = null
where kind = 'document_region' and document_id is null;

alter table src add constraint src_document_region_page_check
  check (kind <> 'document_region' or (document_id is not null and page_no is not null) or document_detached);

create function oh_scrub_detached_source() returns trigger language plpgsql as $$
begin
  new.document_detached := true;
  new.label := null;
  new.page_no := null;
  new.bbox := null;
  new.import_ref := null;
  new.extraction_run_id := null;
  new.candidate_row_id := null;
  return new;
end;
$$;

create trigger src_scrub_detached_document before update of document_id on src
  for each row when (old.document_id is not null and new.document_id is null)
  execute function oh_scrub_detached_source();

-- Quotes store excerpts separately from the note body. Remove them when their documents go away.
delete from note_quote where document_id is null;

create function oh_delete_detached_note_quote() returns trigger language plpgsql as $$
begin
  delete from note_quote where id = new.id;
  return null;
end;
$$;

create trigger note_quote_delete_detached_document after update of document_id on note_quote
  for each row when (old.document_id is not null and new.document_id is null)
  execute function oh_delete_detached_note_quote();
