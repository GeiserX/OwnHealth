### Fixed

- **Genome: a ClinVar change leaves the history with its withdrawn finding, also when the file names the chromosome by its accession (#581).** A file can write `NC_000002.12` for chromosome 2. A change that names no finding was then not matched to the finding at the same place, and it stayed in the list after the withdrawal.
