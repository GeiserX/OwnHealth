### Fixed

- **Genome: a finding that was not read counts nowhere as a result (#542).** A row of the genome file can carry a phenotype while its own call state says the site was not read. It could still raise a gene and medicine flag, put a badge on a medicine, count in the overview, show as found and actionable in the gene grid, and appear in the doctor summary. All of these now leave it out, and the gene shows as not assessed. When two files hold the same finding, a result that was read now wins over one that was not.
