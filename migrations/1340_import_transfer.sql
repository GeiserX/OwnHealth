-- Transfers stage bytes separately from documents and jobs. The profile key protects the filename
-- and each chunk. A closed review releases its reservation and removes the encrypted chunks.
create table import_transfer (
    id uuid primary key,
    token_id uuid not null references api_token on delete cascade,
    household_id uuid not null references household on delete cascade,
    profile_id uuid not null references profile on delete cascade,
    kind text not null check (kind in ('document', 'wearables', 'genome')),
    metadata bytea not null,
    expected_bytes bigint not null check (expected_bytes > 0),
    next_offset bigint not null default 0 check (next_offset >= 0 and next_offset <= expected_bytes),
    expires_at timestamptz not null,
    proposal_id uuid unique references review_item on delete cascade
);

create index on import_transfer (household_id, expires_at);
create index on import_transfer (profile_id);
create index on import_transfer (token_id);

create table import_transfer_chunk (
    transfer_id uuid not null references import_transfer on delete cascade,
    byte_offset bigint not null check (byte_offset >= 0),
    ciphertext bytea not null check (octet_length(ciphertext) between 29 and 524316),
    primary key (transfer_id, byte_offset)
);

create function settle_import_transfer() returns trigger language plpgsql as $$
begin
    if new.status in ('rejected', 'dismissed') and old.status = 'open' then
        delete from import_transfer_chunk
        where transfer_id = (select id from import_transfer where proposal_id = new.id);
        update import_transfer set metadata = ''::bytea where proposal_id = new.id;
    elsif new.status = 'open' and old.status in ('rejected', 'dismissed')
          and exists (select from import_transfer where proposal_id = new.id) then
        raise exception 'A discarded transfer cannot be reopened' using errcode = 'check_violation';
    end if;
    return new;
end;
$$;

create trigger review_import_transfer_settle
    after update of status on review_item
    for each row when (old.status is distinct from new.status and new.ref_table = 'import_transfer')
    execute function settle_import_transfer();
