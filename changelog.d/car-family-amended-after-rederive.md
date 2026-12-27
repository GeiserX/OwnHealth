### Fixed

- **A changed value can be accepted after an update of OwnHealth recalculated the earlier result.** An update can store a new version of a result although nothing you read in it changed. A changed value that was waiting to replace that result was then refused for good. The accept now replaces the newest version (#651).
- **An update from the source of a result can be accepted after such a recalculation too.** A newer FHIR file can bring another value for a result you already have. That update was refused in the same way, and now replaces the newest version. If a person corrected the result while the update waited, the update is still refused (#651).
