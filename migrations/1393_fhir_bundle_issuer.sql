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

-- Single-bundle files keep the issuer their document recorded. A multi-card file's issuer per card
-- is unknown, so its bundles only match themselves until a card is imported again.
insert into fhir_bundle_issuer (document_id, bundle_key, issuer)
select distinct d.id, regexp_replace(refs.import_ref, '/[^/]+/[^/]+$', ''),
       case when jsonb_typeof(d.flags->'shc') = 'array' and jsonb_array_length(d.flags->'shc') > 1
            then null else d.flags->>'fhir_issuer' end
from document d
join (
  select s.document_id, s.import_ref from src s
  where s.kind = 'fhir_import' and s.document_id is not null and s.import_ref like '%/%/%'
  union
  select r.document_id, r.payload->'src'->>'import_ref' from review_item r
  where r.document_id is not null and r.payload->'src'->>'kind' = 'fhir_import'
    and r.payload->'src'->>'import_ref' like '%/%/%'
) refs on refs.document_id = d.id
where d.flags ? 'fhir_issuer'
on conflict do nothing;

-- The resource a shared relative's revision received, and the source that sent it. A revision that
-- received nothing (a person's correction) no longer repeats an earlier revision's resource, so a
-- repeat is compared with what the same issuer last sent for the same resource.
alter table family_ancestor_revision add column received_src_id text references src on delete set null;
create index on family_ancestor_revision (received_src_id);
-- A correction that cites a FHIR source and holds another resource than its parent received it.
update family_ancestor_revision r set received_src_id = r.src_id
from src s, family_ancestor_revision p
where s.id = r.src_id and s.kind = 'fhir_import' and p.id = r.previous_id
  and r.received_fhir is not null and r.received_fhir is distinct from p.received_fhir;
-- A relative's first revision received its resource with the link the import created.
update family_ancestor_revision r set received_src_id = (
  select m.src_id from family_member m join src s on s.id = m.src_id
  where m.ancestor_id = r.ancestor_id and s.kind = 'fhir_import'
  order by m.recorded_at, m.id limit 1)
where r.previous_id is null and r.received_fhir is not null;
-- What is left was carried forward from an earlier revision.
update family_ancestor_revision set received_fhir = null
where received_fhir is not null and received_src_id is null;
