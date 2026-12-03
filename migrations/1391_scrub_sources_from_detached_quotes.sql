-- 1390 establishes the flag and scrubs subsequent deletions. Apply it to the additional
-- pre-1390 sources identified by their detached quotes before those quotes were removed.
update src
set document_detached = true, label = null, page_no = null, bbox = null,
    import_ref = null, extraction_run_id = null, candidate_row_id = null
where document_id is null and id in (select src_id from detached_source_quote_backfill);

drop table detached_source_quote_backfill;
