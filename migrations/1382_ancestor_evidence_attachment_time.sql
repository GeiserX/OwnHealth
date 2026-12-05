-- An as-of read must not reveal a file adopted from staging after its cutoff.
alter table family_ancestor_document add column attached_at timestamptz;
