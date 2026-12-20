# Genome fixtures (synthetic)

`ownhealth.genome-facts/v1` files for the synthetic Rivera family: Alex (30x WGS), Sam (variant-only
VCF, facts only) and Lucía (a minor). They are copies of what `backend/src/ownhealth/genome/synthetic.py`
generates, and `tests/genome/test_genome_schema.py` fails when the two drift. `files` is empty here:
the tests and the demo seed build the matching VCF, gVCF and `.tbi` files with pysam and list them.

Genotypes, scores and recommendation text are invented; the recommendation fields are stand-ins, not
CPIC quotes.

`owngenome-shape.genome-facts.json` is different: it holds made-up values in the exact shape OwnGenome's `og facts` writes (mirrored from OwnGenome commit `f66aa4ed`, `rust/crates/og-facts`). PGx calls cite no site and carry `value.call_state`; HLA has one fact per tested allele; the PRS carries `effect_evaluated_in`; coverage rows carry notes; there is no fingerprint and no `qc`; the VCF is listed but not uploaded. `server/crates/ownhealth-genome/tests/owngenome_shape.rs` imports it end to end. When OwnGenome changes what it writes, change this file in the same pull request as the OwnHealth change that reads it. No rsIDs, and no genotype of any person.
