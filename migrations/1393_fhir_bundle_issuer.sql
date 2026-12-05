-- Who issued each FHIR bundle a document holds. A SMART Health Card file holds one bundle per card,
-- and each card can come from another issuer, so the document-wide `fhir_issuer` flag cannot say who
-- sent a given resource. A null issuer means the bundle does not say. A bundle is keyed as its
-- resources' `src.import_ref` starts: `<bundle_key>/<type>/<id>`. A Bundle.id has no length limit,
-- so the key is indexed by its hash.
create table fhir_bundle_issuer (
  document_id uuid not null references document on delete cascade,
  bundle_key text not null,
  issuer text
);
create unique index fhir_bundle_issuer_key on fhir_bundle_issuer (document_id, md5(bundle_key));

-- The issuer of bundle `bundle` of document `doc`. A document imported since this migration records
-- each of its bundles. A document imported before it records none, and is not read back here: the
-- released `src.import_ref` does not say where a Bundle.id with a `/` ends, so no bundle key is
-- rebuilt from it. Such a document keeps the issuer the released code used, its `fhir_issuer` flag,
-- when it holds one bundle (a FHIR, C-CDA, Apple Health or SMART Health Link file). A SMART Health
-- Card file (flag `shc`) can hold several cards from several issuers, and the flag names only the
-- last card's bundle, so its issuer is unknown: only the same bundle of the same document matches it.
create function fhir_source_issuer(doc uuid, bundle text) returns text language sql stable as $$
  select case
    when exists (select 1 from fhir_bundle_issuer b where b.document_id = doc)
      then (select b.issuer from fhir_bundle_issuer b
            where b.document_id = doc and md5(b.bundle_key) = md5(bundle) and b.bundle_key = bundle)
    else (select d.flags->>'fhir_issuer' from document d where d.id = doc and not d.flags ? 'shc')
  end
$$;

-- The source that sent the resource a shared relative's revision received. A revision that received
-- nothing (a person's correction) names none, so a repeat is compared with what the same issuer last
-- sent. A revision stored before this column keeps its resource with no source: nothing here can say
-- who sent it, so a later file that matches that relative goes to review.
alter table family_ancestor_revision add column received_src_id text references src on delete set null;
create index on family_ancestor_revision (received_src_id);
