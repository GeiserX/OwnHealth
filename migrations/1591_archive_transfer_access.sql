-- Keep the scope requirement after staged bytes and encrypted metadata are cleared.
alter table import_transfer add column archive_access_required boolean not null default false;
