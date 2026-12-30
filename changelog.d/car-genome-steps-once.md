### Changed

- **An agent reads the steps to run again once per page.** `get_genome_findings` gave the same three OwnGenome steps with every finding that was out of date. They now stand once in `data.rerun_steps`, on each page with such a finding. `stale` of a finding keeps `since` and `by`. An agent or script that read `stale.rerun_steps` in this answer must read `data.rerun_steps`. `check_drug` and the REST API are unchanged.
- **The first page holds more findings.** The repeated steps no longer use its space.
