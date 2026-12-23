-- 1902 genome: the site and alleles of the ClinVar record an event is about (#514), so a withdrawal hides
-- the events of the finding's own variant and no other event in the same gene. clinvar_carried has them for
-- the latest compared release only, and drops them when a later release has no such record. Filled here
-- from the sites still stored; the next comparison fills the events of the records it carries.
alter table genome_event
  add column if not exists chrom text,
  add column if not exists pos bigint,
  add column if not exists ref_allele text,
  add column if not exists alt_allele text;

update genome_event e set chrom = s.chrom, pos = s.pos, ref_allele = s.ref_allele, alt_allele = s.alt_allele
  from (select distinct on (dataset_id, variation_id) * from (
          select dataset_id, variation_id, chrom, pos, ref_allele, alt_allele, 0 as n from clinvar_carried
          union all
          select dataset_id, variation_id, chrom, pos, ref_allele, alt_allele, 1 from clinvar_withdrawn_baseline) k
        where chrom is not null and pos is not null and ref_allele is not null and alt_allele is not null
        order by dataset_id, variation_id, n) s
 where s.dataset_id = e.dataset_id and s.variation_id = e.variation_id and e.pos is null;
