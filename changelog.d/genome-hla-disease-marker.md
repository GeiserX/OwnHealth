### Fixed

- **Genome: an HLA result about a disease no longer counts as a drug result.** A marker such as HLA-DQ2.5 or HLA-B*27:05 got a box under "Pharmacogenes (CPIC)", framed as a call that changes the CPIC guidance, and could read stale after a new PharmCAT release. It now shows in the findings table only (#418).
- **Agents see which HLA allele a finding tested.** The short answer of `get_genome_findings` gave several rows for one HLA gene with nothing to tell them apart. Each row now names its marker and says whether it is present (#418).
- **Genome: a structural variant says what it is.** Its row left the variant column empty. The row now gives the type, the place and the number of copies. A finding with an unknown zygosity no longer shows a code (#418).
