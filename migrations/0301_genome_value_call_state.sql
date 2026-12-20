-- 0301 genome: a finding with no cited site takes the call state its facts file states.
-- Before this release the importer read the call state only from cited sites and otherwise guessed it
-- from the diplotype, so an OwnGenome PGx call such as `Reference/Reference` or CYP2C19 `*38/*38`
-- (no sites, `value.call_state` "ref") was stored as "alt", and an HLA marker as no call state at all.
-- The facts-file record is kept verbatim in `fact`, so the stored column is recomputed from it here,
-- exactly as the importer now does. Only this projection column changes; the record stays as imported.

alter table genome_finding disable trigger genome_finding_lifecycle;

update genome_finding f
   set call_state = f.fact->'value'->>'call_state'
 where f.fact->'value'->>'call_state' in ('ref', 'alt', 'no_call', 'not_on_array', 'not_covered')
   and f.call_state is distinct from f.fact->'value'->>'call_state'
   and not exists (
         select 1 from jsonb_array_elements(
                  case when jsonb_typeof(f.fact->'variants') = 'array' then f.fact->'variants' else '[]'::jsonb end) v
          where coalesce(v->'genotype'->>'call_state', '') <> '');

alter table genome_finding enable trigger genome_finding_lifecycle;
