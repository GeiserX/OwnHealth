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

-- Each bundle a stored FHIR document cites, from its facts and from its review items, with the
-- resource stored under that reference. The importer built `src.import_ref` as
-- `<bundle_key>/<resourceType>/<id>`, and released importers kept a `/` in a Bundle.id and in a
-- resource id, so the text alone does not say where the bundle key ends. The stored resource does:
-- the bundle key is the reference without exactly `/<its resourceType>/<its id>`. An item held
-- without a projection stores `src.import_ref` alone, with no `src.kind`, and keeps the resource in
-- `resource`; an item held with a projection keeps it in the projection's `fhir`.
create temporary table fhir_bundle_ref (document_id uuid, import_ref text, resource jsonb) on commit drop;

-- Every table whose facts keep their FHIR resource and their source.
do $$
declare t record;
begin
  for t in
    select c.table_name from information_schema.columns c
    join information_schema.columns f on f.table_schema = c.table_schema and f.table_name = c.table_name
         and f.column_name = 'fhir' and f.data_type = 'jsonb'
    join information_schema.tables b on b.table_schema = c.table_schema and b.table_name = c.table_name
         and b.table_type = 'BASE TABLE'
    where c.table_schema = current_schema() and c.column_name = 'src_id'
  loop
    execute format(
      'insert into fhir_bundle_ref select s.document_id, s.import_ref, f.fhir from %I f join src s on s.id = f.src_id
       where s.kind = ''fhir_import'' and s.document_id is not null and s.import_ref is not null',
      t.table_name);
  end loop;
end $$;

-- A shared relative keeps the resource it received in its revision, not in its profile's link.
insert into fhir_bundle_ref
select s.document_id, s.import_ref, r.received_fhir from family_ancestor_revision r join src s on s.id = r.src_id
where s.kind = 'fhir_import' and s.document_id is not null and s.import_ref is not null
  and r.received_fhir is not null;

insert into fhir_bundle_ref
select r.document_id, r.payload->'src'->>'import_ref',
       coalesce(nullif(r.payload->'resource', 'null'::jsonb), nullif(r.payload->'member'->'fhir', 'null'::jsonb),
                nullif(r.payload->'record'->'fhir', 'null'::jsonb),
                nullif(r.payload->'observation'->'fhir', 'null'::jsonb))
from review_item r
where r.document_id is not null and r.kind in ('candidate_row', 'fhir_unmapped')
  and coalesce(r.payload->'src'->>'kind', 'fhir_import') = 'fhir_import'
  and r.payload->'src'->>'import_ref' is not null;

-- A file keeps the issuer its document recorded. A SMART Health Card's issuer is its verified signer
-- with that key, as `fhir::signed_issuer_key` computes it: first 16 hex digits of the SHA-256 of
-- `signed:<iss>|<key>`. A card whose bundle had no key (the flag is null) names no issuer, as the
-- importer records it. A file of several cards does not say which card the recorded key came from,
-- so its bundles name no issuer and match only themselves until a card is imported again.
-- The id is written as the importer wrote it (`py_str`): a string as is, an integer in digits, true
-- as `True`, and for a resource with no id (null, empty, zero or false) the `sha-<16 hex>` hash of its
-- JSON, which holds no `/`. A reference that does not end in exactly its resource's type and id (an
-- id of another shape, a projection that lost its id) gets no row: its bundle's issuer stays
-- unknown, so a later match waits for a person and replaces nothing. No row shape stops the upgrade.
insert into fhir_bundle_issuer (document_id, bundle_key, issuer)
select distinct d.id, left(refs.import_ref, length(refs.import_ref) - length(refs.suffix)),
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
  select r.document_id, r.import_ref,
         '/' || (r.resource->>'resourceType') || '/'
             || case when r.resource->'id' is null
                          or r.resource->'id' in ('null', '""', 'false', '0', '[]', '{}')
                       then substring(r.import_ref from '/(sha-[0-9a-f]{16})$')
                     when jsonb_typeof(r.resource->'id') = 'string' then r.resource->>'id'
                     when jsonb_typeof(r.resource->'id') = 'number' and r.resource->>'id' ~ '^-?[0-9]+$'
                       then r.resource->>'id'
                     when r.resource->'id' = 'true'::jsonb then 'True'
                end as suffix
  from fhir_bundle_ref r
  where jsonb_typeof(r.resource) = 'object' and jsonb_typeof(r.resource->'resourceType') = 'string'
) refs on refs.document_id = d.id
where d.flags ? 'fhir_issuer' and refs.suffix is not null
  and length(refs.import_ref) >= length(refs.suffix)
  and right(refs.import_ref, length(refs.suffix)) = refs.suffix
on conflict do nothing;

-- The source that sent the resource a shared relative's revision received. A revision that received
-- nothing (a person's correction) names none, so a repeat is compared with what the same issuer last
-- sent. A revision stored before this column keeps its resource with no source: nothing here can say
-- who sent it, so a later file that matches that relative goes to review.
alter table family_ancestor_revision add column received_src_id text references src on delete set null;
create index on family_ancestor_revision (received_src_id);
