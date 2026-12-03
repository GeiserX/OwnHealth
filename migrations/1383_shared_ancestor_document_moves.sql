-- A moved FHIR resource keeps its household ancestor while the new owner's import is pending.
-- The match comes from the previous link's stored provenance, never from an ancestor ID in FHIR.
create table family_ancestor_document_move (
  document_id uuid not null references document on delete cascade,
  import_ref text not null,
  ancestor_id uuid not null references family_ancestor on delete cascade,
  pending boolean not null default true,
  primary key (document_id, import_ref)
);
create index family_ancestor_document_move_ancestor on family_ancestor_document_move (ancestor_id);
