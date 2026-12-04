-- Who issued each FHIR bundle a document holds. A SMART Health Card file holds one bundle per card,
-- and each card can come from another issuer, so the document-wide `fhir_issuer` flag cannot say who
-- sent a given resource. A null issuer means the bundle does not say. A bundle is keyed as its
-- resources' `src.import_ref` starts: `<bundle_key>/<type>/<id>`.
create table fhir_bundle_issuer (
  document_id uuid not null references document on delete cascade,
  bundle_key text not null,
  issuer text,
  primary key (document_id, bundle_key)
);

-- Each bundle a stored FHIR document cites, from its facts and from its review items. An item held
-- without a projection stores `src.import_ref` alone, with no `src.kind`. The bundle key is what
-- comes before the resource type, so a resource id with a `/` in it (released importers kept
-- them) still gives its bundle.
-- A file keeps the issuer its document recorded. A SMART Health Card's issuer is its verified signer
-- with that key, as `fhir::signed_issuer_key` computes it: first 16 hex digits of the SHA-256 of
-- `signed:<iss>|<key>`. A card whose bundle had no key (the flag is null) names no issuer, as the
-- importer records it. A file of several cards does not say which card the recorded key came from,
-- so its bundles name no issuer and match only themselves until a card is imported again.
insert into fhir_bundle_issuer (document_id, bundle_key, issuer)
select distinct d.id, substring(refs.import_ref from '^(.*?)/[A-Z][A-Za-z]*/'),
       case when jsonb_typeof(d.flags->'shc') <> 'array' or d.flags->'shc' is null
              then d.flags->>'fhir_issuer'
            when jsonb_array_length(d.flags->'shc') = 1 and d.flags->'shc'->0->>'iss' is not null
                 and d.flags->>'fhir_issuer' is not null
              then left(encode(sha256(convert_to(
                     'signed:' || (d.flags->'shc'->0->>'iss') || '|' || (d.flags->>'fhir_issuer'),
                     'UTF8')), 'hex'), 16)
       end
from document d
join (
  select s.document_id, s.import_ref from src s
  where s.kind = 'fhir_import' and s.document_id is not null and s.import_ref like '%/%/%'
  union
  select r.document_id, r.payload->'src'->>'import_ref' from review_item r
  where r.document_id is not null and r.kind in ('candidate_row', 'fhir_unmapped')
    and coalesce(r.payload->'src'->>'kind', 'fhir_import') = 'fhir_import'
    and r.payload->'src'->>'import_ref' like '%/%/%'
) refs on refs.document_id = d.id
where d.flags ? 'fhir_issuer'
on conflict do nothing;

-- The source that sent the resource a shared relative's revision received. A revision that received
-- nothing (a person's correction) names none, so a repeat is compared with what the same issuer last
-- sent. A revision stored before this column keeps its resource with no source: nothing here can say
-- who sent it, so a later file that matches that relative goes to review.
alter table family_ancestor_revision add column received_src_id text references src on delete set null;
create index on family_ancestor_revision (received_src_id);
