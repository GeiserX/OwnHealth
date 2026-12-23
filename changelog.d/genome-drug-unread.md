### Fixed

- **Drug check: a gene that was not read is not used as a result (#541).** A row of the genome file can carry a phenotype while its own call state says the site was not read. The drug check listed it as a finding and quoted the recommendation for that phenotype. The gene is now listed as not assessed, and the recommendation is chosen without it. A normal result for one HLA marker no longer answers for another marker that was not read.
