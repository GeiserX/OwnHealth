-- A document can name another one: the earlier report it replaces, a file it is probably the same as, or the locked
-- original it was unlocked from. When that one was moved to another profile, deleting the profile failed (issue 658).
-- The document that stays now lets go of the deleted one, as results and review items do since 1895.
alter table document
  drop constraint document_supersedes_document_fkey,
  drop constraint document_near_duplicate_of_fkey,
  drop constraint document_derived_from_fkey;
alter table document
  add constraint document_supersedes_document_fkey
    foreign key (supersedes_document) references document(id) on delete set null,
  add constraint document_near_duplicate_of_fkey
    foreign key (near_duplicate_of) references document(id) on delete set null,
  add constraint document_derived_from_fkey
    foreign key (derived_from) references document(id) on delete set null;
