### Fixed

- **Genome: a scan that the old app finishes during an upgrade is done again (#565).** The old app could mark a genome as scanned after the upgrade had cleared that mark. Its scan does not store the malformed short records, so a lookup behind a closed gate could answer "reference" where it should say unknown. Each scan now stores its version, and a scan by an older version does not count. The first start after the upgrade scans every genome once more in the background. Migration 1905.
