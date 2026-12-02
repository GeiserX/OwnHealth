alter table document
    add column title text,
    add column report_date date,
    add column revision uuid not null default gen_random_uuid();

create function revise_document() returns trigger language plpgsql as $$
begin
    if row(new.profile_id, new.title, new.report_date, new.doc_type, new.status,
           new.reported_at, new.collected_at, new.pages)
       is distinct from row(old.profile_id, old.title, old.report_date, old.doc_type, old.status,
                            old.reported_at, old.collected_at, old.pages) then
        new.revision := gen_random_uuid();
    end if;
    return new;
end;
$$;

create trigger document_revision before update on document
    for each row execute function revise_document();

alter table import_transfer
    add column document_id uuid references document on delete set null,
    add column job_id bigint references job on delete set null;
