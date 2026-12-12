-- What a lab row's reference range is read with: where its numeric bounds come from (received,
-- typed or printed), the unit the range and its bounds belong to, and the language its text is read
-- in. Every writer stores it and rederive reads it, so they judge the row on the same inputs.
-- Rows stored before this migration keep null, and rederive reads their basis as before (from the
-- row's source, unit and report language) until a writer stores the row again.

alter table observation
  add column ref_basis jsonb
    check (
      ref_basis is null
      -- `is true`, so an object missing `source` or `lang` (a null predicate) is refused
      or (jsonb_typeof(ref_basis) = 'object'
          and ref_basis->>'source' in ('received', 'typed', 'printed')
          and jsonb_typeof(ref_basis->'lang') = 'string'
          and jsonb_typeof(coalesce(ref_basis->'unit', 'null'::jsonb)) in ('string', 'null')) is true
    );
