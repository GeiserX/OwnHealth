-- The resource a structured source sent for a lab row, kept apart from the resource the row is
-- exported with. Every writer now builds the exported resource (`observation.fhir`) from the row as
-- it was judged: the flag, the reference range, the value's unit and code, and the effective time
-- come from the row, so the export never says what the row does not. What arrived is kept here, and
-- version identity, the source's UCUM code and its language are read from it. Rows stored before
-- this migration keep null: their `fhir` is what arrived, and readers fall back to it.

alter table observation
  add column source_fhir jsonb
    check (source_fhir is null or jsonb_typeof(source_fhir) = 'object');
