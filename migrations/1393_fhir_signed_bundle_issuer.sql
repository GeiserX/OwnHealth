-- Verified issuer identity belongs to the imported facts even when retraction clears
-- a document's import state. Only signed bundles use this table, with their compact JWS keys.
create table fhir_signed_bundle_issuer (
    document_id uuid not null references document(id) on delete cascade,
    bundle_key text not null,
    issuer jsonb not null,
    primary key (document_id, bundle_key)
);

insert into fhir_signed_bundle_issuer (document_id, bundle_key, issuer)
select d.id, bundle.key, bundle.value
from document d
cross join lateral jsonb_each(
    case when jsonb_typeof(d.flags->'fhir_bundles') = 'object'
         then d.flags->'fhir_bundles' else '{}'::jsonb end
) bundle
where bundle.value->>'signer' is not null;
