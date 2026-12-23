### Fixed

- **Genome: a drug gene with no result in the file reads as unknown, never as nothing found (#539).** A genome file can mark a gene as covered and hold no result for it. An AI agent that asked for that gene got an empty answer with no warning. The gene is now listed as not assessed, with a reason. A normal result is a finding of its own and still answers as before.

### Changed

- **API: `pgx_grid` in the genome answer gives such a gene the status `not_assessed` (#539).** It was `no_finding` or `partial`. The `coverage` field beside it still says how far the gene was read, and the Genome screen shows the same words as before.
