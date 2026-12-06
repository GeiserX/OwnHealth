-- The bundle key can contain slashes and can be longer than a B-tree index entry.
-- Rows from older importers keep their original citation and document issuer.
alter table src add column fhir_bundle_key text;
