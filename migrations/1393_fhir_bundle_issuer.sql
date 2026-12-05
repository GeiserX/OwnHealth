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

-- The issuer of bundle `bundle` of document `doc`. A bundle imported since this migration has its own
-- row, and that row decides. A key with no row was written before this migration, and no key is
-- rebuilt from it: the released `src.import_ref` does not say where a Bundle.id with a `/` ends. Such a
-- key keeps the issuer the released code used, the document's `fhir_issuer` flag, when the document
-- holds one bundle (a FHIR, C-CDA, Apple Health or SMART Health Link file). The same bytes read by
-- another importer since (a SMART Health Link import, then a pull of the same ID-less file) add a row
-- for their own key only, so the flag still answers for the older key. A SMART Health Card file (flag
-- `shc`) can hold several cards from several issuers, and the flag names only the last card's bundle,
-- so a card with no row has an unknown issuer: only the same bundle of the same document matches it.
create function fhir_source_issuer(doc uuid, bundle text) returns text language sql stable as $$
  select case
    when exists (select 1 from fhir_bundle_issuer b
                 where b.document_id = doc and md5(b.bundle_key) = md5(bundle) and b.bundle_key = bundle)
      then (select b.issuer from fhir_bundle_issuer b
            where b.document_id = doc and md5(b.bundle_key) = md5(bundle) and b.bundle_key = bundle)
    else (select d.flags->>'fhir_issuer' from document d where d.id = doc and not d.flags ? 'shc')
  end
$$;

-- The issuer key a release before 1393 matched card `bundle` of SMART Health Card file `doc` by: the
-- document's `fhir_issuer` flag, the unsigned key of its last card, when the key has no row. Null for
-- any other key. Such a card's signer is unknown, but the release took a later card whose bundle had
-- this key for the same issuer: a changed resource waited for a person. A card imported since writes
-- its signed key into the flag, which never equals an unsigned key.
create function fhir_legacy_card_issuer(doc uuid, bundle text) returns text language sql stable as $$
  select d.flags->>'fhir_issuer' from document d
  where d.id = doc and d.flags ? 'shc'
    and not exists (select 1 from fhir_bundle_issuer b
                    where b.document_id = doc and md5(b.bundle_key) = md5(bundle) and b.bundle_key = bundle)
$$;

-- Whether keys `a` and `b` of document `doc` name the same bundle. A SMART Health Card file holds one
-- bundle per card, each under its own key. Any other document holds one bundle (NDJSON lines and an
-- Apple Health export's records are read as one), and each importer that read its bytes keyed it its
-- own way (`shl-…` for a SMART Health Link, `doc-…` for an upload or a pull of an ID-less file), so
-- every key of it names that one bundle, as the released code read it.
create function fhir_same_bundle(doc uuid, a text, b text) returns boolean language sql stable as $$
  select a = b or exists (select 1 from document d where d.id = doc and not d.flags ? 'shc')
$$;

-- The source that sent the resource a shared relative's revision received. A revision that received
-- nothing (a person's correction) names none, so a repeat is compared with what the same issuer last
-- sent. A revision stored before this column keeps its resource with no source: nothing here can say
-- who sent it, so a later file that matches that relative goes to review.
alter table family_ancestor_revision add column received_src_id text references src on delete set null;
create index on family_ancestor_revision (received_src_id);
